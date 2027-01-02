//! Lowering for homogeneous bounded dynamic task groups (`s.group` / `s.group_with`) inside
//! `async scope(mut tasks) |s| { ... }`.
//!
//! Each specialization lowers to ONE reusable stackless coroutine poll function
//! `__trout_tg_poll_<N>(__frame: PtrI64, __cancel: I64) -> I64` without unrolling capacity
//! into the program. All child locals live across suspension points, local `StackAllocWords`,
//! and local `PoolInit` arenas are lifted into fixed word offsets inside `__frame`, so
//! `capacity` disjoint slots are allocated once from the caller's `@stack` pool and work
//! identically across Cranelift, LLVM (native & Wasm), SimRuntime, and the MIR interpreter.
use super::*;
use MirOperand::{ConstF32, ConstF64, ConstI64 as C, Local};
use trout_runtime::{
    executor::{EXEC_ERR_CLOSED, EXEC_ERR_QUEUE_FULL},
    standard_io::{IO_PENDING, Op, Subsystem},
    task_pool::{
        GROUP_ERR_BUDGET_EXCEEDED, GROUP_ERR_CANCELLED, GROUP_ERR_CLOSED, GROUP_ERR_DRAIN_REQUIRED,
        GROUP_ERR_EMPTY, GROUP_ERR_FAILED, GROUP_ERR_FULL, GROUP_QUERY_BUDGET_BYTES,
        GROUP_QUERY_CAPACITY, GROUP_QUERY_COMPLETED, GROUP_QUERY_FRAME_BYTES,
        GROUP_QUERY_IS_CLOSED, GROUP_QUERY_IS_FAILED, GROUP_QUERY_LIVE, GROUP_QUERY_RESERVE_STATUS,
        GROUP_QUERY_RESERVED_BYTES, GROUP_QUERY_SHARED_BYTES, GROUP_QUERY_SLOT_BYTES,
        MAX_GROUP_CAPACITY, SlotId,
    },
};
use trout_syntax::span::Span;

pub(super) const TG_PENDING: i64 = 0;
pub(super) const TG_OK: i64 = 1;
const TG_ERR: i64 = 2;
pub(super) const TG_CANCELLED: i64 = 3;

pub(super) const PC_COMPLETE: i64 = -1;
const PC_FAILED: i64 = -2;
const PC_CANCELLED: i64 = -3;

// Enum discriminant tags matching `std/task.tr`.
const GERR_INVALID_CAPACITY: i64 = 0;
const GERR_POOL_EXHAUSTED: i64 = 1;
const GERR_FULL: i64 = 2;
const GERR_DRAIN_REQUIRED: i64 = 3;
const GERR_CLOSED: i64 = 4;
const GERR_FAILED: i64 = 5;
const GERR_CANCELLED: i64 = 6;
const GERR_BUDGET_EXCEEDED: i64 = 7;

const SERR_FULL: i64 = 0;
const SERR_DRAIN_REQUIRED: i64 = 1;
const SERR_CLOSED: i64 = 2;
const SERR_FAILED: i64 = 3;
const SERR_CANCELLED: i64 = 4;
const SERR_BUDGET_EXCEEDED: i64 = 5;

const NERR_EMPTY: i64 = 0;
const NERR_FAILED: i64 = 1;

#[derive(Clone)]
pub(super) struct ActiveGroup {
    pub(super) poll_ready_fn: String,
    pub(super) cancel_pending_fn: String,
    pub(super) frames_base: String,
    pub(super) active_flag: String,
    pub(super) frame_words: u64,
    pub(super) ctx_off: u64,
    pub(super) in_off: u64,
    pub(super) out_off: u64,
    pub(super) ctx_local: Option<LoweredVal>,
    pub(super) in_ty: ResolvedTy,
    pub(super) out_ty: ResolvedTy,
    pub(super) err_ty: ResolvedTy,
    pub(super) in_is_conn_handle: bool,
    /// When backed by a persistent `Executor`, stores `(exec_id_local, worker_poll_fn)`.
    pub(super) executor: Option<(String, String)>,
}

#[derive(Clone)]
pub(super) struct GroupScopeCtx {
    pub(super) scope_var: String,
    pub(super) tasks_cap: MirOperand,
    pub(super) scope_depth: usize,
    pub(super) parent: Option<scope::Child>,
    pub(super) active: Option<ActiveGroup>,
    /// A call with its state in a pool that the scope's body waits on.
    pub(super) waiting: Option<dyn_async::PoolFrame>,
}

struct FrameLayout {
    total_words: u64,
    ctx_off: u64,
    in_off: u64,
    out_off: u64,
}

enum WorkerKind<'a> {
    Named {
        tmpl: Box<FnTemplate>,
        subst: BTreeMap<String, ResolvedTy>,
    },
    Closure {
        params: &'a [String],
        body: &'a Expr,
    },
}

/// Scans an `async scope` body for calls on `scope_var` without descending into nested scopes
/// that shadow `scope_var`. Returns `(group_calls, static_scope_calls)`.
pub(super) fn scan_scope_uses(body: &Block, scope_var: &str) -> (usize, usize) {
    fn walk_block(b: &Block, scope_var: &str, group: &mut usize, stat: &mut usize) {
        for s in &b.stmts {
            match &s.kind {
                StmtKind::Let { value, .. }
                | StmtKind::Pool { value, .. }
                | StmtKind::Assign { value, .. }
                | StmtKind::Expr(value) => walk_expr(value, scope_var, group, stat),
            }
        }
        if let Some(t) = &b.tail {
            walk_expr(t, scope_var, group, stat);
        }
    }
    fn walk_expr(e: &Expr, scope_var: &str, group: &mut usize, stat: &mut usize) {
        match &e.kind {
            ExprKind::AsyncScope {
                pool_expr,
                scope_var: inner_var,
                body,
            } => {
                walk_expr(&pool_expr.expr, scope_var, group, stat);
                if inner_var != scope_var {
                    walk_block(body, scope_var, group, stat);
                }
            }
            ExprKind::Call { callee, args } => {
                let base = match &callee.kind {
                    ExprKind::Bracket { target, .. } => target.as_ref(),
                    _ => callee,
                };
                if let ExprKind::Field { target, name } = &base.kind
                    && matches!(&target.kind, ExprKind::Ident(n) if n == scope_var)
                {
                    if matches!(
                        name.as_str(),
                        "group"
                            | "group_with"
                            | "group_budgeted"
                            | "group_with_budget"
                            | "group_on"
                            | "group_with_on"
                            | "group_budgeted_on"
                            | "group_with_budget_on"
                    ) {
                        *group += 1;
                    } else if matches!(name.as_str(), "spawn" | "try_join" | "race") {
                        *stat += 1;
                    }
                }
                walk_expr(callee, scope_var, group, stat);
                for a in args {
                    walk_expr(&a.expr, scope_var, group, stat);
                }
            }
            ExprKind::Block(b) => walk_block(b, scope_var, group, stat),
            ExprKind::If {
                cond,
                then_branch,
                else_branch,
            } => {
                walk_expr(cond, scope_var, group, stat);
                walk_block(then_branch, scope_var, group, stat);
                if let Some(eb) = else_branch {
                    walk_expr(eb, scope_var, group, stat);
                }
            }
            ExprKind::Match { scrutinee, arms } => {
                walk_expr(scrutinee, scope_var, group, stat);
                for a in arms {
                    walk_expr(&a.body, scope_var, group, stat);
                }
            }
            ExprKind::While { cond, body, .. } => {
                walk_expr(cond, scope_var, group, stat);
                walk_block(body, scope_var, group, stat);
            }
            ExprKind::For { iter, body, .. } => {
                walk_expr(iter, scope_var, group, stat);
                walk_block(body, scope_var, group, stat);
            }
            ExprKind::Grouped(x)
            | ExprKind::Await(x)
            | ExprKind::Try(x)
            | ExprKind::Unary { expr: x, .. }
            | ExprKind::Cast { expr: x, .. }
            | ExprKind::Old(x)
            | ExprKind::Field { target: x, .. } => walk_expr(x, scope_var, group, stat),
            ExprKind::Return(Some(x)) => walk_expr(x, scope_var, group, stat),
            ExprKind::Binary { lhs, rhs, .. } => {
                walk_expr(lhs, scope_var, group, stat);
                walk_expr(rhs, scope_var, group, stat);
            }
            ExprKind::Tuple(es) | ExprKind::ArrayLit(es) => {
                for x in es {
                    walk_expr(x, scope_var, group, stat);
                }
            }
            ExprKind::StructLit { fields, .. } => {
                for f in fields {
                    walk_expr(&f.value, scope_var, group, stat);
                }
            }
            ExprKind::Bracket { target, items } => {
                walk_expr(target, scope_var, group, stat);
                for it in items {
                    if let BracketItem::Expr(x) = it {
                        walk_expr(x, scope_var, group, stat);
                    }
                }
            }
            ExprKind::Closure { params, body, .. } if !params.iter().any(|p| p == scope_var) => {
                walk_expr(body, scope_var, group, stat);
            }
            _ => {}
        }
    }
    let (mut g, mut s) = (0, 0);
    walk_block(body, scope_var, &mut g, &mut s);
    (g, s)
}

impl WorkspaceIndex {
    /// Whether `ty` can go into a task's frame. `shared` allows a `std::state::State`, whose
    /// pool the caller has checked.
    fn check_group_by_value(
        &self,
        ty: &ResolvedTy,
        shared: bool,
        depth: usize,
    ) -> Result<(), LowerError> {
        if depth > 64 {
            return Err(err("task group type nesting limit exceeded"));
        }
        match ty {
            ResolvedTy::Int(_)
            | ResolvedTy::I128
            | ResolvedTy::U128
            | ResolvedTy::F32
            | ResolvedTy::F64
            | ResolvedTy::Unit => Ok(()),
            ResolvedTy::Tuple(ts) => ts
                .iter()
                .try_for_each(|t| self.check_group_by_value(t, shared, depth + 1)),
            ResolvedTy::Struct { name, .. } if trout_check::thread_handle(name) => Ok(()),
            ResolvedTy::Struct { name, .. } if shared && trout_check::state_handle(name) => Ok(()),
            ResolvedTy::Struct { name, type_args } if !trout_check::linear_handle(name) => {
                if matches!(
                    name.as_str(),
                    "std__channel__Channel" | "std__channel__Oneshot"
                ) {
                    return Err(err(
                        "channels cannot be transferred into a dynamic task group",
                    ));
                }
                if name.starts_with("std__")
                    && self.structs.get(name).is_some_and(|s| s.region.is_some())
                {
                    return Err(err(format!(
                        "pool-backed struct `{name}` cannot cross a dynamic task group boundary"
                    )));
                }
                let fields = self.struct_fields(name, type_args)?;
                fields
                    .iter()
                    .try_for_each(|(_, fty, _)| self.check_group_by_value(fty, shared, depth + 1))
            }
            ResolvedTy::Enum { name, type_args } => {
                let variants = self.enum_variants(name, type_args)?;
                for (_, _, fields) in variants {
                    for fty in fields {
                        self.check_group_by_value(&fty, shared, depth + 1)?;
                    }
                }
                Ok(())
            }
            _ => Err(err(format!(
                "type `{ty}` is not pure by-value data allowed across a dynamic task group boundary"
            ))),
        }
    }

    fn check_group_input(&self, ty: &ResolvedTy) -> Result<bool, LowerError> {
        if let ResolvedTy::Struct { name, .. } = ty
            && trout_check::group_connection_handle(name)
        {
            return Ok(true);
        }
        self.check_group_by_value(ty, false, 0)?;
        Ok(false)
    }
}

impl FnLowerer<'_> {
    fn group_rt_call(&mut self, op: Op, arg: MirOperand) -> MirOperand {
        self.runtime_call(
            Subsystem::symbol_for(op),
            MirType::I64,
            vec![
                (C(op as i64), MirType::I64),
                (C(0), MirType::PtrI64),
                (C(0), MirType::I64),
                (arg, MirType::I64),
                (C(0), MirType::PtrI64),
            ],
        )
    }

    fn group_rt_call_with_owner(
        &mut self,
        op: Op,
        data: MirOperand,
        len: MirOperand,
        arg: MirOperand,
        owner: MirOperand,
    ) -> MirOperand {
        self.runtime_call(
            Subsystem::symbol_for(op),
            MirType::I64,
            vec![
                (C(op as i64), MirType::I64),
                (data, MirType::PtrI64),
                (len, MirType::I64),
                (arg, MirType::I64),
                (owner, MirType::PtrI64),
            ],
        )
    }

    fn slot_frame_ptr(
        &mut self,
        frames_base: &str,
        slot_id: MirOperand,
        frame_words: u64,
    ) -> String {
        let idx = self.math(MirBinOp::BitAnd, slot_id, C(SlotId::INDEX_MASK as i64));
        let bytes = self.math(MirBinOp::Mul, idx, C((frame_words * 8) as i64));
        let ptr = self.fresh_local("tg_slot_ptr", MirType::PtrI64);
        self.emit(MirStmt::PtrOffset {
            dst: ptr.clone(),
            base: frames_base.to_string(),
            bytes,
        });
        ptr
    }

    pub(super) fn lower_dynamic_group_scope(
        &mut self,
        capacity: MirOperand,
        scope_var: &str,
        body: &Block,
        expected: Option<&ResolvedTy>,
    ) -> Result<LoweredVal, LowerError> {
        let vars = self.vars.clone();
        let closures = self.closures.clone();
        let scope_depth = self.regions.scopes.len();
        self.regions.scopes.push(None);
        self.regions.file_owners.push(Vec::new());

        let mut parent = self.task.take();
        if let Some(p) = parent.as_mut()
            && let Some(pb) = p.budget.clone()
        {
            p.budget_used = true;
            self.call_coop_budget_sync(Local(pb));
        }
        let prev_group = self.group_scope.replace(GroupScopeCtx {
            scope_var: scope_var.to_string(),
            tasks_cap: capacity,
            scope_depth,
            parent,
            active: None,
            waiting: None,
        });

        for stmt in &body.stmts {
            if self.terminated {
                break;
            }
            self.lower_stmt(stmt)?;
        }
        let result = if self.terminated {
            LoweredVal::Unit
        } else if let Some(tail) = &body.tail {
            self.lower_expr(tail, expected)?
        } else {
            LoweredVal::Unit
        };

        if !self.terminated {
            self.emit_active_group_teardown();
        }

        let finished_ctx = self.group_scope.take().unwrap();
        self.group_scope = prev_group;
        self.task = finished_ctx.parent;
        self.vars = vars;
        self.closures = closures;

        if !self.terminated {
            let src = self.value_region(&result);
            self.regions.check_depth(
                src,
                scope_depth,
                "it is the value of the task scope that owns it",
            );
            self.drop_scopes_from(scope_depth);
            if self.task.as_ref().is_some_and(|p| p.budget.is_some()) {
                self.call_coop_budget_sync(C(-1));
                self.emit_coop_checkpoint();
            }
        }
        self.regions.scopes.pop();
        self.regions.file_owners.pop();
        Ok(result)
    }

    /// Runs structured teardown of the active dynamic task group if it was initialized:
    /// cancels any remaining active/reserved/completed slots, runs their cleanup blocks,
    /// calls `Op::ScopeEnd`, and marks `active_flag = 0`.
    pub(super) fn emit_active_group_teardown(&mut self) {
        let Some(active) = self.group_scope.as_ref().and_then(|g| g.active.clone()) else {
            return;
        };
        if self.terminated {
            return;
        }
        let do_teardown = self.fresh_bb("tg_teardown");
        let after = self.fresh_bb("tg_teardown_done");
        let is_live = self.compare(Local(active.active_flag.clone()), MirCmp::Ne, C(0));
        self.branch(is_live, &do_teardown, &after);
        self.start_block(do_teardown);
        let _ = self.group_rt_call(Op::GroupCancelAll, C(0));
        self.emit(MirStmt::Call {
            dst: None,
            callee: active.cancel_pending_fn.clone().into(),
            args: vec![(Local(active.frames_base.clone()), MirType::PtrI64)],
        });
        let end_rc = self.group_rt_call(Op::ScopeEnd, C(0));
        let ok = self.compare(end_rc, MirCmp::Eq, C(0));
        self.emit_trap_if_zero(ok, 106);
        self.emit(MirStmt::Assign {
            dst: active.active_flag.clone(),
            val: C(0),
        });
        self.terminate(MirTerminator::Jump(after.clone()));
        self.start_block(after);
    }

    /// Called by `terminate()` on early `return` / `?` leaving `target_depth` so no dynamic
    /// task group can ever outlive or leak past its enclosing `async scope`.
    pub(super) fn emit_group_teardown_for_return(&mut self, target_depth: usize) {
        let should_teardown = self
            .group_scope
            .as_ref()
            .is_some_and(|g| g.scope_depth >= target_depth && g.active.is_some());
        if should_teardown {
            self.emit_active_group_teardown();
        }
    }

    /// Lowers a suspendable I/O/timer/channel call executed by the producer body inside an active
    /// dynamic task group scope. While the producer is suspended (`IO_PENDING`), this drives all
    /// ready child slots and waits on the combined wait set (producer + all active children).
    pub(super) fn group_producer_suspendable_call(
        &mut self,
        _op: Op,
        name: &str,
        params: Vec<(MirOperand, MirType)>,
    ) -> MirOperand {
        self.pump_group_until_ready(IO_PENDING, |this| {
            this.runtime_call(name, MirType::I64, params)
        })
    }

    /// Repeats `call` in the body of a group's scope while it returns `pending`, and runs the
    /// group's tasks in between.
    pub(super) fn pump_group_until_ready(
        &mut self,
        pending: i64,
        call: impl FnOnce(&mut Self) -> MirOperand,
    ) -> MirOperand {
        let Some(active) = self.group_scope.as_ref().and_then(|g| g.active.clone()) else {
            return call(self);
        };
        let resume_bb = self.fresh_bb("tg_prod_resume");
        let pending_bb = self.fresh_bb("tg_prod_pending");
        let ready_bb = self.fresh_bb("tg_prod_ready");
        let res_local = self.fresh_local("tg_prod_io", MirType::I64);
        self.terminate(MirTerminator::Jump(resume_bb.clone()));

        self.start_block(resume_bb.clone());
        let select_bb = self.fresh_bb("tg_prod_sel");
        let call_bb = self.fresh_bb("tg_prod_call");
        let is_active = self.compare(Local(active.active_flag.clone()), MirCmp::Ne, C(0));
        self.branch(is_active, &select_bb, &call_bb);
        self.start_block(select_bb);
        let _ = self.group_rt_call(Op::GroupSelectProducer, C(0));
        self.terminate(MirTerminator::Jump(call_bb.clone()));

        self.start_block(call_bb);
        let n = call(self);
        self.emit(MirStmt::Assign {
            dst: res_local.clone(),
            val: n.clone(),
        });
        let is_pending = self.compare(n, MirCmp::Eq, C(pending));
        let can_pump = self.compare(Local(active.active_flag.clone()), MirCmp::Ne, C(0));
        let should_pump = self.math(MirBinOp::BitAnd, is_pending, can_pump);
        self.branch(should_pump, &pending_bb, &ready_bb);

        self.start_block(pending_bb);
        self.emit(MirStmt::Call {
            dst: None,
            callee: active.poll_ready_fn.clone().into(),
            args: vec![(Local(active.frames_base.clone()), MirType::PtrI64)],
        });
        self.emit_group_wait_or_park(&active);
        self.emit(MirStmt::Call {
            dst: None,
            callee: active.poll_ready_fn.clone().into(),
            args: vec![(Local(active.frames_base.clone()), MirType::PtrI64)],
        });
        self.terminate(MirTerminator::Jump(resume_bb));

        self.start_block(ready_bb);
        Local(res_local)
    }

    fn emit_group_wait_or_park(&mut self, active: &ActiveGroup) {
        self.emit_group_wait_or_park_with_timeout(active, C(0));
    }

    fn emit_group_wait_or_park_with_timeout(
        &mut self,
        active: &ActiveGroup,
        timeout_ms: MirOperand,
    ) {
        let has_parent = self
            .group_scope
            .as_ref()
            .is_some_and(|g| g.parent.is_some());
        if has_parent {
            let abort_bb = self.fresh_bb("tg_nested_abort");
            let cont_bb = self.fresh_bb("tg_nested_cont");
            let mut parent = self.group_scope.as_mut().unwrap().parent.take().unwrap();
            let parent_depth = parent.depth;
            let parent_assembled = parent.assembled.clone();
            self.park_scope_with_timeout(&mut parent, &abort_bb, timeout_ms);
            self.group_scope.as_mut().unwrap().parent = Some(parent);
            self.terminate(MirTerminator::Jump(cont_bb.clone()));

            self.start_block(abort_bb);
            if let Some(call) = self.group_scope.as_ref().and_then(|g| g.waiting.clone()) {
                let _ = self.group_rt_call(Op::GroupSelectProducer, C(0));
                self.poll_pool_frame(&call, -1);
            }
            let _ = self.group_rt_call(Op::GroupCancelAll, C(0));
            self.emit(MirStmt::Call {
                dst: None,
                callee: active.cancel_pending_fn.clone().into(),
                args: vec![(Local(active.frames_base.clone()), MirType::PtrI64)],
            });
            let _ = self.group_rt_call(Op::ScopeEnd, C(0));
            self.emit(MirStmt::Assign {
                dst: active.active_flag.clone(),
                val: C(0),
            });
            self.drop_scopes_from(parent_depth);
            self.terminate(MirTerminator::Jump(parent_assembled));

            self.start_block(cont_bb);
        } else {
            let rc = self.group_rt_call(Op::ScopeWait, timeout_ms);
            let ok = self.compare(rc, MirCmp::Eq, C(0));
            self.emit_trap_if_zero(ok, 106);
        }
    }

    /// Attempts to lower `s.group(...)`, `s.group_with(...)`, or any method on `std__task__TaskGroup`.
    pub(super) fn try_lower_task_group_call(
        &mut self,
        callee: &Expr,
        args: &[CallArg],
    ) -> Result<Option<LoweredVal>, LowerError> {
        let (base, explicit) = match &callee.kind {
            ExprKind::Bracket { target, items } => (target.as_ref(), items.as_slice()),
            _ => (callee, &[][..]),
        };
        let ExprKind::Field { target, name } = &base.kind else {
            return Ok(None);
        };

        // 1. `s.group(...)`, `s.group_with(...)`, `s.group_budgeted(...)`, `s.group_with_budget(...)`,
        //    and persistent executor variants `s.group_on(...)`, `s.group_with_on(...)`,
        //    `s.group_budgeted_on(...)`, `s.group_with_budget_on(...)`.
        if let ExprKind::Ident(recv_name) = &target.kind
            && self
                .group_scope
                .as_ref()
                .is_some_and(|g| g.scope_var == *recv_name)
            && matches!(
                name.as_str(),
                "group"
                    | "group_with"
                    | "group_budgeted"
                    | "group_with_budget"
                    | "group_on"
                    | "group_with_on"
                    | "group_budgeted_on"
                    | "group_with_budget_on"
            )
        {
            let with_ctx = matches!(
                name.as_str(),
                "group_with" | "group_with_budget" | "group_with_on" | "group_with_budget_on"
            );
            let with_budget = matches!(
                name.as_str(),
                "group_budgeted"
                    | "group_with_budget"
                    | "group_budgeted_on"
                    | "group_with_budget_on"
            );
            let on_executor = matches!(
                name.as_str(),
                "group_on" | "group_with_on" | "group_budgeted_on" | "group_with_budget_on"
            );
            return self
                .lower_group_create(with_ctx, with_budget, on_executor, explicit, args)
                .map(Some);
        }

        // 2. Methods on a `std__task__TaskGroup[In, Out, E]` value.
        if let Some(ResolvedTy::Struct {
            name: recv_ty_name, ..
        }) = self.peek_expr_resolved_ty(target)
            && recv_ty_name == "std__task__TaskGroup"
        {
            return self.lower_group_method(target, name, args).map(Some);
        }

        Ok(None)
    }

    fn lower_group_create(
        &mut self,
        with_ctx: bool,
        with_budget: bool,
        on_executor: bool,
        explicit: &[BracketItem],
        args: &[CallArg],
    ) -> Result<LoweredVal, LowerError> {
        if self
            .group_scope
            .as_ref()
            .is_some_and(|g| g.active.is_some())
        {
            return Err(err("at most one task group may be created per async scope"));
        }
        let expected_args =
            3 + usize::from(with_ctx) + usize::from(with_budget) + usize::from(on_executor);
        if args.len() != expected_args {
            return Err(err(format!(
                "task group creation expects {expected_args} arguments, got {}",
                args.len()
            )));
        }

        // Arg 0: mut frames: @stack
        if args[0].mode != ParamMode::Mut {
            return Err(err("task group requires `mut frames: @stack`"));
        }
        let LoweredVal::Scalar {
            op: Local(frames_pool_local),
            ty: ResolvedTy::StackPool,
        } = self.lower_expr(&args[0].expr, None)?
        else {
            return Err(err("task group backing storage must be a StackPool"));
        };

        // Arg 1: capacity: i64
        let cap_op = self.int_expr(&args[1].expr)?;

        let mut next_idx = 2usize;
        // Optional budget_bytes: i64
        let budget_op = if with_budget {
            let b = self.int_expr(&args[next_idx].expr)?;
            next_idx += 1;
            Some(b)
        } else {
            None
        };

        // Optional persistent Executor handle
        let exec_id_local = if on_executor {
            let ev = self.lower_expr(&args[next_idx].expr, None)?;
            let exec_ptr = match ev {
                LoweredVal::AggregatePtr {
                    ptr_local,
                    ty: ResolvedTy::Struct { ref name, .. },
                } if name == "std__task__Executor" => ptr_local,
                _ => {
                    return Err(err(
                        "persistent task group requires a `std::task::Executor` handle",
                    ));
                }
            };
            let handle_word = self.word(&exec_ptr, 0);
            let dst = self.fresh_local("tg_exec_id", MirType::I64);
            self.emit(MirStmt::Assign {
                dst: dst.clone(),
                val: handle_word,
            });
            next_idx += 1;
            Some(dst)
        } else {
            None
        };

        // Optional ctx
        let (ctx_val, ctx_ty) = if with_ctx {
            let v = self.lower_expr(&args[next_idx].expr, None)?;
            let ty = v.ty();
            self.index.check_group_by_value(&ty, !on_executor, 0)?;
            let scope = self.group_scope.as_ref().map_or(0, |g| g.scope_depth + 1);
            let src = self.value_region(&v);
            self.regions.check_depth(
                src,
                scope,
                "the tasks of the group can use it until the scope ends",
            );
            next_idx += 1;
            (Some(v), Some(ty))
        } else {
            (None, None)
        };

        // Worker arg
        let worker_expr = &args[next_idx].expr;
        let (worker_kind, in_ty, out_ty, err_ty) =
            self.resolve_group_worker(worker_expr, with_ctx, ctx_ty.as_ref(), explicit)?;

        let in_is_conn_handle = self.index.check_group_input(&in_ty)?;
        if on_executor && in_is_conn_handle {
            return Err(err(
                "persistent executor worker input must be a copied value, not a scheduler-pinned connection handle",
            ));
        }
        self.index.check_group_by_value(&out_ty, false, 0)?;
        self.index.check_group_by_value(&err_ty, false, 0)?;

        // Generate ONE reusable poll function + two tiny drive/cancel helpers for this specialization.
        // A worker can make groups of its own, so the number is taken before it is lowered.
        let spec_id = self.index.next_group;
        self.index.next_group += 1;
        let (poll_fn_name, layout) = self.build_group_poll_fn(
            spec_id,
            worker_kind,
            ctx_ty.as_ref(),
            &in_ty,
            &out_ty,
            &err_ty,
            on_executor,
        )?;
        let cancel_pending_fn =
            self.build_group_cancel_helper(spec_id, &poll_fn_name, layout.total_words, on_executor);
        let poll_ready_fn = self.build_group_poll_ready_helper(
            spec_id,
            &poll_fn_name,
            &cancel_pending_fn,
            layout.total_words,
            on_executor,
        );
        if on_executor {
            self.index
                .runtime_fns
                .entry("trout_rt_executor_submit".into())
                .or_insert_with(|| MirExternFn {
                    name: "trout_rt_executor_submit".into(),
                    params: vec![MirType::I64, MirType::I64, MirType::PtrI64, MirType::PtrI64],
                    ret_ty: MirType::I64,
                });
        }

        let group_ty = ResolvedTy::Struct {
            name: "std__task__TaskGroup".into(),
            type_args: vec![in_ty.clone(), out_ty.clone(), err_ty.clone()],
        };
        let group_err_ty = ResolvedTy::Enum {
            name: "std__task__GroupError".into(),
            type_args: vec![],
        };
        let res_ty = ResolvedTy::Enum {
            name: "Result".into(),
            type_args: vec![group_ty, group_err_ty],
        };
        let out_ptr = self.alloc_aggregate("tg_create_res", &res_ty)?;

        let frames_base = self.fresh_local("tg_frames_base", MirType::PtrI64);
        let active_flag = self.fresh_local("tg_active", MirType::I64);
        self.emit(MirStmt::Assign {
            dst: active_flag.clone(),
            val: C(0),
        });
        // Initialize frames_base to a valid dummy pointer (out_ptr) before conditional PoolAlloc
        // so MIR interpreter never observes an uninitialized PtrI64 on error branches.
        self.emit(MirStmt::Assign {
            dst: frames_base.clone(),
            val: Local(out_ptr.clone()),
        });

        let tasks_cap = self.group_scope.as_ref().unwrap().tasks_cap.clone();
        let frame_bytes = layout
            .total_words
            .checked_mul(8)
            .ok_or_else(|| err("task group frame size overflow"))?;
        let max_by_overflow = (i64::MAX as u64 / frame_bytes.max(8)).min(MAX_GROUP_CAPACITY as u64);

        let check_ok_bb = self.fresh_bb("tg_cap_ok");
        let invalid_cap_bb = self.fresh_bb("tg_invalid_cap");
        let pool_ok_bb = self.fresh_bb("tg_pool_ok");
        let pool_full_bb = self.fresh_bb("tg_pool_full");
        let begin_fail_bb = self.fresh_bb("tg_begin_fail");
        let budget_err_bb = self.fresh_bb("tg_budget_err");
        let attach_bb = self.fresh_bb("tg_attach");
        let attach_fail_bb = self.fresh_bb("tg_attach_fail");
        let closed_err_bb = self.fresh_bb("tg_closed_err");
        let started_bb = self.fresh_bb("tg_started");
        let done_bb = self.fresh_bb("tg_create_done");

        // Validate 1 <= cap <= tasks_cap && cap <= max_by_overflow BEFORE touching `frames`.
        let gt0 = self.compare(cap_op.clone(), MirCmp::Gt, C(0));
        let le_tasks = self.compare(cap_op.clone(), MirCmp::Le, tasks_cap);
        let le_max = self.compare(cap_op.clone(), MirCmp::Le, C(max_by_overflow as i64));
        let ok1 = self.math(MirBinOp::BitAnd, gt0, le_tasks);
        let cap_valid = self.math(MirBinOp::BitAnd, ok1, le_max);
        self.branch(cap_valid, &check_ok_bb, &invalid_cap_bb);

        self.start_block(invalid_cap_bb.clone());
        self.put_word(&out_ptr, 0, C(0)); // Result::Err
        self.put_word(&out_ptr, 1, C(GERR_INVALID_CAPACITY));
        self.terminate(MirTerminator::Jump(done_bb.clone()));

        self.start_block(check_ok_bb);
        // Save the `frames` bump cursor before reservation so any runtime failure rolls back atomically.
        let saved_frames_used = self.word(&frames_pool_local, 2);
        let total_words = self.math(MirBinOp::Mul, cap_op.clone(), C(layout.total_words as i64));
        let alloc_ok = self.fresh_local("tg_alloc_ok", MirType::I64);
        let alloc_ptr = self.fresh_local("tg_alloc_ptr", MirType::PtrI64);
        self.emit(MirStmt::PoolAllocI64 {
            pool: frames_pool_local.clone(),
            len: total_words,
            dst_ok: alloc_ok.clone(),
            dst_ptr: alloc_ptr.clone(),
            fallible: true,
        });
        self.branch(Local(alloc_ok), &pool_ok_bb, &pool_full_bb);

        self.start_block(pool_full_bb);
        self.put_word(&out_ptr, 0, C(0)); // Result::Err
        self.put_word(&out_ptr, 1, C(GERR_POOL_EXHAUSTED));
        self.terminate(MirTerminator::Jump(done_bb.clone()));

        self.start_block(pool_ok_bb);
        let (budget_data, budget_len) = if let Some(b_op) = budget_op {
            let b_ptr = self.fresh_local("tg_budget_buf", MirType::PtrI64);
            self.emit(MirStmt::StackAllocWords {
                dst: b_ptr.clone(),
                words: 1,
            });
            self.put_word(&b_ptr, 0, b_op);
            (Local(b_ptr), C(8))
        } else {
            (C(0), C(0))
        };
        let begin_rc = self.group_rt_call_with_owner(
            Op::GroupBegin,
            budget_data,
            budget_len,
            cap_op.clone(),
            C(frame_bytes as i64),
        );
        let begin_ok = self.compare(begin_rc.clone(), MirCmp::Eq, C(0));
        if exec_id_local.is_some() {
            self.branch(begin_ok, &attach_bb, &begin_fail_bb);
        } else {
            self.branch(begin_ok, &started_bb, &begin_fail_bb);
        }

        // Atomic rollback: restore `frames.used` cursor before returning error.
        self.start_block(begin_fail_bb);
        self.put_word(&frames_pool_local, 2, saved_frames_used.clone());
        let is_budget_err = self.compare(begin_rc, MirCmp::Eq, C(GROUP_ERR_BUDGET_EXCEEDED));
        self.branch(is_budget_err, &budget_err_bb, &invalid_cap_bb);

        self.start_block(budget_err_bb);
        self.put_word(&out_ptr, 0, C(0)); // Result::Err
        self.put_word(&out_ptr, 1, C(GERR_BUDGET_EXCEEDED));
        self.terminate(MirTerminator::Jump(done_bb.clone()));

        if let Some(ref eid) = exec_id_local {
            self.start_block(attach_bb);
            let attach_rc = self.group_rt_call(Op::ExecutorGroupAttach, Local(eid.clone()));
            let attach_ok = self.compare(attach_rc.clone(), MirCmp::Eq, C(0));
            self.branch(attach_ok, &started_bb, &attach_fail_bb);

            self.start_block(attach_fail_bb);
            let _ = self.group_rt_call(Op::ScopeEnd, C(0));
            self.put_word(&frames_pool_local, 2, saved_frames_used);
            let is_closed = self.compare(attach_rc, MirCmp::Eq, C(EXEC_ERR_CLOSED));
            self.branch(is_closed, &closed_err_bb, &invalid_cap_bb);

            self.start_block(closed_err_bb);
            self.put_word(&out_ptr, 0, C(0)); // Result::Err
            self.put_word(&out_ptr, 1, C(GERR_CLOSED));
            self.terminate(MirTerminator::Jump(done_bb.clone()));
        }

        self.start_block(started_bb);
        self.emit(MirStmt::Assign {
            dst: frames_base.clone(),
            val: Local(alloc_ptr),
        });
        self.emit(MirStmt::Assign {
            dst: active_flag.clone(),
            val: C(1),
        });
        self.put_word(&out_ptr, 0, C(1)); // Result::Ok
        self.put_word(&out_ptr, 1, C(0)); // TaskGroup.frames (placeholder; real PtrI64 in ActiveGroup)
        self.put_word(&out_ptr, 2, cap_op); // TaskGroup.capacity
        self.terminate(MirTerminator::Jump(done_bb.clone()));

        self.start_block(done_bb);

        self.group_scope.as_mut().unwrap().active = Some(ActiveGroup {
            poll_ready_fn,
            cancel_pending_fn,
            frames_base,
            active_flag,
            frame_words: layout.total_words,
            ctx_off: layout.ctx_off,
            in_off: layout.in_off,
            out_off: layout.out_off,
            ctx_local: ctx_val,
            in_ty,
            out_ty,
            err_ty,
            in_is_conn_handle,
            executor: exec_id_local.map(|eid| (eid, poll_fn_name)),
        });
        // Mark the returned Result[TaskGroup, GroupError] with the scope's region depth so
        // the region check rejects returning `TaskGroup` out of `async scope`.
        let owner = self.regions.scope_origin("the task group");
        self.regions.mark(&out_ptr, owner);

        Ok(LoweredVal::AggregatePtr {
            ptr_local: out_ptr,
            ty: res_ty,
        })
    }

    fn resolve_group_worker<'a>(
        &self,
        worker: &'a Expr,
        with_ctx: bool,
        ctx_ty: Option<&ResolvedTy>,
        scope_explicit: &[BracketItem],
    ) -> Result<(WorkerKind<'a>, ResolvedTy, ResolvedTy, ResolvedTy), LowerError> {
        let (worker_base, worker_explicit) = match &worker.kind {
            ExprKind::Bracket { target, items } => (target.as_ref(), items.as_slice()),
            _ => (worker, &[][..]),
        };
        let resolve_items = |items: &[BracketItem]| -> Result<Vec<ResolvedTy>, LowerError> {
            let mut out = Vec::new();
            for item in items {
                match item {
                    BracketItem::Type(t) => out.push(self.index.resolve_type(t, &self.subst)?),
                    BracketItem::Expr(Expr {
                        kind: ExprKind::Ident(n),
                        ..
                    }) => {
                        let te = TypeExpr {
                            kind: TypeKind::Named {
                                path: Path {
                                    segments: vec![PathSegment {
                                        name: n.clone(),
                                        sep: PathSep::None,
                                    }],
                                    span: Span::new(0, 0),
                                },
                                member: None,
                                args: vec![],
                                region: None,
                            },
                            span: Span::new(0, 0),
                        };
                        out.push(self.index.resolve_type(&te, &self.subst)?);
                    }
                    _ => {}
                }
            }
            Ok(out)
        };

        match &worker_base.kind {
            ExprKind::Ident(n) if !self.vars.contains_key(n) && !self.closures.contains_key(n) => {
                let tmpl = self
                    .index
                    .fns
                    .get(n)
                    .cloned()
                    .ok_or_else(|| err(format!("unknown task group worker `{n}`")))?;
                let explicit_tys = resolve_items(worker_explicit)?;
                self.resolve_named_worker_types(tmpl, with_ctx, ctx_ty, &explicit_tys)
            }
            ExprKind::Path(p) => {
                let path = p.display_str().replace('.', "::");
                let key = match self.index.names.resolve(&path) {
                    trout_check::callable_keys::Resolution::Free(k)
                    | trout_check::callable_keys::Resolution::Path(k) => k.to_owned(),
                    _ => path.clone(),
                };
                let tmpl = self
                    .index
                    .fns
                    .get(&key)
                    .or_else(|| {
                        self.index
                            .qualified_fns
                            .get(&path)
                            .and_then(|k| self.index.fns.get(k))
                    })
                    .cloned()
                    .ok_or_else(|| err(format!("unknown task group worker `{path}`")))?;
                let explicit_tys = resolve_items(worker_explicit)?;
                self.resolve_named_worker_types(tmpl, with_ctx, ctx_ty, &explicit_tys)
            }
            ExprKind::Closure { params, body, .. } => {
                let expected = if with_ctx { 2 } else { 1 };
                if params.len() != expected {
                    return Err(err(format!(
                        "task group closure expects {expected} parameter(s)"
                    )));
                }
                // Reject any implicit outer captures.
                let mut bad_cap: Option<String> = None;
                trout_syntax::visit::expr(body, &mut |e| {
                    if bad_cap.is_some() {
                        return;
                    }
                    if let ExprKind::Ident(n) = &e.kind
                        && !params.contains(n)
                        && (self.vars.contains_key(n) || self.closures.contains_key(n))
                    {
                        bad_cap = Some(n.clone());
                    }
                });
                if let Some(c) = bad_cap {
                    return Err(err(format!(
                        "task group worker closure cannot capture outer variable `{c}`"
                    )));
                }
                let explicit_tys = resolve_items(scope_explicit)?;
                let in_ty = explicit_tys
                    .first()
                    .cloned()
                    .unwrap_or(ResolvedTy::Int(IntKind::I64));
                let (out_ty, err_ty) = if explicit_tys.len() >= 3 {
                    (explicit_tys[1].clone(), explicit_tys[2].clone())
                } else {
                    self.peek_closure_result_types(params, body, ctx_ty, &in_ty)?
                };
                Ok((WorkerKind::Closure { params, body }, in_ty, out_ty, err_ty))
            }
            _ => Err(err(
                "task group worker must be a named function or capture-free closure",
            )),
        }
    }

    fn resolve_named_worker_types<'a>(
        &self,
        tmpl: FnTemplate,
        with_ctx: bool,
        ctx_ty: Option<&ResolvedTy>,
        explicit_tys: &[ResolvedTy],
    ) -> Result<(WorkerKind<'a>, ResolvedTy, ResolvedTy, ResolvedTy), LowerError> {
        let expected_params = if with_ctx { 2 } else { 1 };
        if tmpl.decl.sig.params.len() != expected_params {
            return Err(err(format!(
                "task group worker `{}` expects {expected_params} parameter(s)",
                tmpl.decl.sig.name
            )));
        }
        let type_generics: Vec<String> = tmpl
            .decl
            .sig
            .generics
            .iter()
            .filter(|g| !g.is_effect)
            .map(|g| g.name.clone())
            .collect();
        let mut subst = BTreeMap::new();
        for (g, t) in type_generics.iter().zip(explicit_tys.iter()) {
            subst.insert(g.clone(), t.clone());
        }
        if with_ctx
            && let (
                Some(Param::Named {
                    ty: ParamType::Type(pt),
                    ..
                }),
                Some(ct),
            ) = (tmpl.decl.sig.params.first(), ctx_ty)
        {
            infer_resolved_subst(pt, ct, &type_generics, &mut subst);
        }

        let in_param = &tmpl.decl.sig.params[if with_ctx { 1 } else { 0 }];
        let Param::Named {
            ty: ParamType::Type(in_pt),
            ..
        } = in_param
        else {
            return Err(err("task group worker cannot take a shared @stack pool"));
        };
        let in_ty = self.index.resolve_type(in_pt, &subst)?;
        let ret_ast = tmpl
            .decl
            .sig
            .ret_type
            .as_ref()
            .ok_or_else(|| err("task group worker must return Result[Out, E]"))?;
        let ret_ty = self.index.resolve_type(ret_ast, &subst)?;
        let ResolvedTy::Enum { name, type_args } = ret_ty else {
            return Err(err("task group worker must return Result[Out, E]"));
        };
        if name != "Result" || type_args.len() != 2 {
            return Err(err("task group worker must return Result[Out, E]"));
        }
        let out_ty = type_args[0].clone();
        let err_ty = type_args[1].clone();
        Ok((
            WorkerKind::Named {
                tmpl: Box::new(tmpl),
                subst,
            },
            in_ty,
            out_ty,
            err_ty,
        ))
    }

    fn peek_closure_result_types(
        &self,
        params: &[String],
        body: &Expr,
        ctx_ty: Option<&ResolvedTy>,
        in_ty: &ResolvedTy,
    ) -> Result<(ResolvedTy, ResolvedTy), LowerError> {
        let mut probe_vars = BTreeMap::new();
        if let Some(ct) = ctx_ty {
            probe_vars.insert(
                params[0].clone(),
                VarBinding {
                    mir_name: String::new(),
                    ty: ct.clone(),
                    is_ptr_to_scalar: false,
                },
            );
            probe_vars.insert(
                params[1].clone(),
                VarBinding {
                    mir_name: String::new(),
                    ty: in_ty.clone(),
                    is_ptr_to_scalar: false,
                },
            );
        } else {
            probe_vars.insert(
                params[0].clone(),
                VarBinding {
                    mir_name: String::new(),
                    ty: in_ty.clone(),
                    is_ptr_to_scalar: false,
                },
            );
        }
        // Simple structural peek of closure return type (Ok/Err constructors or called function).
        fn find_ret(
            index: &WorkspaceIndex,
            subst: &BTreeMap<String, ResolvedTy>,
            vars: &BTreeMap<String, VarBinding>,
            e: &Expr,
        ) -> Option<(ResolvedTy, ResolvedTy)> {
            match &e.kind {
                ExprKind::Block(b) => b
                    .tail
                    .as_deref()
                    .and_then(|t| find_ret(index, subst, vars, t)),
                ExprKind::Grouped(x) | ExprKind::Await(x) => find_ret(index, subst, vars, x),
                ExprKind::Call { callee, args } => {
                    if let ExprKind::Ident(n) = &callee.kind
                        && n == "Ok"
                        && let Some(a0) = args.first()
                    {
                        let ok =
                            peek_simple_ty(vars, &a0.expr).unwrap_or(ResolvedTy::Int(IntKind::I64));
                        return Some((ok, ResolvedTy::Int(IntKind::I64)));
                    }
                    let base = match &callee.kind {
                        ExprKind::Bracket { target, .. } => target.as_ref(),
                        _ => callee,
                    };
                    let key = match &base.kind {
                        ExprKind::Ident(n) => Some(n.clone()),
                        ExprKind::Path(p) => {
                            let path = p.display_str().replace('.', "::");
                            Some(match index.names.resolve(&path) {
                                trout_check::callable_keys::Resolution::Free(k)
                                | trout_check::callable_keys::Resolution::Path(k) => k.to_owned(),
                                _ => path.clone(),
                            })
                        }
                        _ => None,
                    }?;
                    let tmpl = index.fns.get(&key)?;
                    let rt = index
                        .resolve_type(tmpl.decl.sig.ret_type.as_ref()?, subst)
                        .ok()?;
                    if let ResolvedTy::Enum { name, type_args } = rt
                        && name == "Result"
                        && type_args.len() == 2
                    {
                        return Some((type_args[0].clone(), type_args[1].clone()));
                    }
                    None
                }
                _ => None,
            }
        }
        fn peek_simple_ty(vars: &BTreeMap<String, VarBinding>, e: &Expr) -> Option<ResolvedTy> {
            match &e.kind {
                ExprKind::IntLit(_) | ExprKind::Binary { .. } => {
                    Some(ResolvedTy::Int(IntKind::I64))
                }
                ExprKind::BoolLit(_) => Some(ResolvedTy::Int(IntKind::Bool)),
                ExprKind::FloatLit(_) => Some(ResolvedTy::F64),
                ExprKind::Ident(n) => vars.get(n).map(|b| b.ty.clone()),
                _ => None,
            }
        }
        Ok(find_ret(self.index, &self.subst, &probe_vars, body)
            .unwrap_or((ResolvedTy::Int(IntKind::I64), ResolvedTy::Int(IntKind::I64))))
    }

    /// Builds ONE reusable stackless poll function `__trout_tg_poll_<spec_id>(__frame, __cancel) -> i64`.
    #[allow(clippy::too_many_arguments)]
    fn build_group_poll_fn(
        &mut self,
        spec_id: usize,
        worker: WorkerKind<'_>,
        ctx_ty: Option<&ResolvedTy>,
        in_ty: &ResolvedTy,
        out_ty: &ResolvedTy,
        err_ty: &ResolvedTy,
        on_executor: bool,
    ) -> Result<(String, FrameLayout), LowerError> {
        let fn_name = format!("__trout_tg_poll_{spec_id}");
        let res_ty = ResolvedTy::Enum {
            name: "Result".into(),
            type_args: vec![out_ty.clone(), err_ty.clone()],
        };
        let ctx_words = match ctx_ty {
            Some(ct) => self.index.word_count(ct)?,
            None => 0,
        };
        let in_words = self.index.word_count(in_ty)?;
        let out_words = self.index.word_count(&res_ty)?;

        let ctx_off = 1u64;
        let in_off = ctx_off + ctx_words;
        let out_off = in_off + in_words;
        let header_words = out_off + out_words;

        let variant_heads = self.variant_heads.clone();
        let subst = match &worker {
            WorkerKind::Named { subst, .. } => subst.clone(),
            WorkerKind::Closure { .. } => self.subst.clone(),
        };
        let std_code = self.std_code;
        let mut child_lowerer = FnLowerer::coroutine(self.index, &fn_name, variant_heads);
        child_lowerer.subst = subst;
        child_lowerer.std_code = std_code;
        // A group passes the turn's budget in place of the cancel flag.
        child_lowerer.open_coroutine((!on_executor).then(|| Local("__cancel".into())));

        let ctx_val = if let Some(ct) = ctx_ty {
            Some(child_lowerer.load_val_from_words("__frame", ctx_off, ct)?)
        } else {
            None
        };
        let in_val = child_lowerer.load_val_from_words("__frame", in_off, in_ty)?;

        let result_val = match worker {
            WorkerKind::Named { tmpl, subst } => {
                let mut arg_ops = Vec::new();
                if let Some(cv) = ctx_val {
                    arg_ops.push(child_lowerer.lowered_to_param_operand(cv)?);
                }
                arg_ops.push(child_lowerer.lowered_to_param_operand(in_val)?);
                child_lowerer.inline_async(
                    &tmpl.decl.sig.name,
                    &tmpl.decl,
                    subst,
                    arg_ops,
                    BTreeMap::new(),
                    res_ty.clone(),
                )?
            }
            WorkerKind::Closure { params, body } => {
                if let Some(cv) = ctx_val {
                    child_lowerer.bind_pattern(
                        &Pattern::Ident(params[0].clone(), Span::new(0, 0)),
                        cv,
                        None,
                    )?;
                    child_lowerer.bind_pattern(
                        &Pattern::Ident(params[1].clone(), Span::new(0, 0)),
                        in_val,
                        None,
                    )?;
                } else {
                    child_lowerer.bind_pattern(
                        &Pattern::Ident(params[0].clone(), Span::new(0, 0)),
                        in_val,
                        None,
                    )?;
                }
                child_lowerer.lower_expr(body, Some(&res_ty))?
            }
        };

        if on_executor
            && child_lowerer
                .task
                .as_ref()
                .is_some_and(|t| !t.sites.is_empty())
        {
            return Err(err(
                "persistent executor worker cannot suspend or await; keep async I/O and timers on the owning scheduler",
            ));
        }
        if !child_lowerer.terminated {
            child_lowerer.store_val_into_words(&result_val, "__frame", out_off)?;
            child_lowerer.drop_scopes_from(0);
            let tag = child_lowerer.word("__frame", out_off as i64);
            let ok_bb = child_lowerer.fresh_bb("tg_ret_ok");
            let err_bb = child_lowerer.fresh_bb("tg_ret_err");
            child_lowerer.branch(tag, &ok_bb, &err_bb);

            child_lowerer.start_block(ok_bb);
            child_lowerer.put_word("__frame", 0, C(PC_COMPLETE));
            child_lowerer.terminate(MirTerminator::ReturnVal(C(TG_OK)));

            child_lowerer.start_block(err_bb);
            child_lowerer.put_word("__frame", 0, C(PC_FAILED));
            child_lowerer.terminate(MirTerminator::ReturnVal(C(TG_ERR)));
        }
        let (mut mfn, sites, tape) = child_lowerer.close_coroutine(&fn_name);
        self.index.tapes.push(tape);
        let total_words = lift_coroutine_frame(&mut mfn, header_words, &sites);
        self.index.helper_fns.insert(fn_name.clone(), mfn);

        Ok((
            fn_name,
            FrameLayout {
                total_words,
                ctx_off,
                in_off,
                out_off,
            },
        ))
    }

    fn lowered_to_param_operand(
        &mut self,
        v: LoweredVal,
    ) -> Result<(MirOperand, MirType), LowerError> {
        match v {
            LoweredVal::Scalar { op, ty } => Ok((op, ty.scalar_mir_type())),
            LoweredVal::AggregatePtr { ptr_local, .. } => Ok((Local(ptr_local), MirType::PtrI64)),
            LoweredVal::Unit => Ok((C(0), MirType::I64)),
            LoweredVal::StrConst(text) => {
                let mat = self.materialize_str_const(&text)?;
                self.lowered_to_param_operand(mat)
            }
        }
    }

    fn build_group_cancel_helper(
        &mut self,
        spec_id: usize,
        poll_fn: &str,
        frame_words: u64,
        on_executor: bool,
    ) -> String {
        let name = format!("__trout_tg_cancel_{spec_id}");
        let op_sym = Subsystem::symbol_for(Op::GroupPopCancel).to_string();
        self.index
            .runtime_fns
            .entry(op_sym.clone())
            .or_insert_with(|| MirExternFn {
                name: op_sym.clone(),
                params: vec![
                    MirType::I64,
                    MirType::PtrI64,
                    MirType::I64,
                    MirType::I64,
                    MirType::PtrI64,
                ],
                ret_ty: MirType::I64,
            });
        let mut locals = BTreeMap::new();
        locals.insert("slot_id".into(), MirType::I64);
        locals.insert("idx".into(), MirType::I64);
        locals.insert("off".into(), MirType::I64);
        locals.insert("slot_ptr".into(), MirType::PtrI64);
        locals.insert("poll_rc".into(), MirType::I64);
        locals.insert("ack_rc".into(), MirType::I64);

        let mut body_stmts = Vec::new();
        if !on_executor {
            body_stmts.extend([
                MirStmt::BinOp {
                    dst: "idx".into(),
                    op: MirBinOp::BitAnd,
                    lhs: Local("slot_id".into()),
                    rhs: C(SlotId::INDEX_MASK as i64),
                    nsw: false,
                },
                MirStmt::BinOp {
                    dst: "off".into(),
                    op: MirBinOp::Mul,
                    lhs: Local("idx".into()),
                    rhs: C((frame_words * 8) as i64),
                    nsw: false,
                },
                MirStmt::PtrOffset {
                    dst: "slot_ptr".into(),
                    base: "__frames".into(),
                    bytes: Local("off".into()),
                },
                MirStmt::Call {
                    dst: Some("poll_rc".into()),
                    callee: poll_fn.into(),
                    args: vec![
                        (Local("slot_ptr".into()), MirType::PtrI64),
                        (C(-1), MirType::I64),
                    ],
                },
            ]);
        }
        body_stmts.push(MirStmt::Call {
            dst: Some("ack_rc".into()),
            callee: op_sym.clone().into(),
            args: vec![
                (C(Op::GroupCancelAck as i64), MirType::I64),
                (C(0), MirType::PtrI64),
                (C(0), MirType::I64),
                (Local("slot_id".into()), MirType::I64),
                (C(0), MirType::PtrI64),
            ],
        });

        let blocks = vec![
            MirBlock {
                label: "entry".into(),
                stmts: vec![],
                term: MirTerminator::Jump("loop".into()),
            },
            MirBlock {
                label: "loop".into(),
                stmts: vec![MirStmt::Call {
                    dst: Some("slot_id".into()),
                    callee: op_sym.into(),
                    args: vec![
                        (C(Op::GroupPopCancel as i64), MirType::I64),
                        (C(0), MirType::PtrI64),
                        (C(0), MirType::I64),
                        (C(0), MirType::I64),
                        (C(0), MirType::PtrI64),
                    ],
                }],
                term: MirTerminator::BranchCmp {
                    lhs: Local("slot_id".into()),
                    cmp: MirCmp::Gt,
                    rhs: C(0),
                    then_bb: "body".into(),
                    else_bb: "done".into(),
                },
            },
            MirBlock {
                label: "body".into(),
                stmts: body_stmts,
                term: MirTerminator::Jump("loop".into()),
            },
            MirBlock {
                label: "done".into(),
                stmts: vec![],
                term: MirTerminator::Return,
            },
        ];
        self.index.helper_fns.insert(
            name.clone(),
            MirFn {
                name: name.clone(),
                export_name: name.clone(),
                params: vec![MirParam {
                    name: "__frames".into(),
                    ty: MirType::PtrI64,
                    readonly: false,
                    noalias: NoAliasJustification::None,
                }],
                ret_ty: MirType::Unit,
                locals,
                blocks,
                proven_verified: false,
                exported: false,
            },
        );
        name
    }

    fn build_group_poll_ready_helper(
        &mut self,
        spec_id: usize,
        poll_fn: &str,
        cancel_fn: &str,
        frame_words: u64,
        on_executor: bool,
    ) -> String {
        let name = format!("__trout_tg_drive_{spec_id}");
        if on_executor {
            let thread_sym = Subsystem::symbol_for(Op::ExecutorGroupPoll).to_string();
            self.index
                .runtime_fns
                .entry(thread_sym.clone())
                .or_insert_with(|| MirExternFn {
                    name: thread_sym.clone(),
                    params: vec![
                        MirType::I64,
                        MirType::PtrI64,
                        MirType::I64,
                        MirType::I64,
                        MirType::PtrI64,
                    ],
                    ret_ty: MirType::I64,
                });
            let mut locals = BTreeMap::new();
            locals.insert("rc".into(), MirType::I64);
            let blocks = vec![MirBlock {
                label: "entry".into(),
                stmts: vec![
                    MirStmt::Call {
                        dst: Some("rc".into()),
                        callee: thread_sym.into(),
                        args: vec![
                            (C(Op::ExecutorGroupPoll as i64), MirType::I64),
                            (C(0), MirType::PtrI64),
                            (C(0), MirType::I64),
                            (C(0), MirType::I64),
                            (C(0), MirType::PtrI64),
                        ],
                    },
                    MirStmt::Call {
                        dst: None,
                        callee: cancel_fn.into(),
                        args: vec![(Local("__frames".into()), MirType::PtrI64)],
                    },
                ],
                term: MirTerminator::Return,
            }];
            self.index.helper_fns.insert(
                name.clone(),
                MirFn {
                    name: name.clone(),
                    export_name: name.clone(),
                    params: vec![MirParam {
                        name: "__frames".into(),
                        ty: MirType::PtrI64,
                        readonly: false,
                        noalias: NoAliasJustification::None,
                    }],
                    ret_ty: MirType::Unit,
                    locals,
                    blocks,
                    proven_verified: false,
                    exported: false,
                },
            );
            return name;
        }
        let op_sym = Subsystem::symbol_for(Op::GroupPopReady).to_string();
        let mut locals = BTreeMap::new();
        locals.insert("turn_budget".into(), MirType::I64);
        locals.insert("slot_id".into(), MirType::I64);
        locals.insert("idx".into(), MirType::I64);
        locals.insert("off".into(), MirType::I64);
        locals.insert("slot_ptr".into(), MirType::PtrI64);
        locals.insert("status".into(), MirType::I64);
        locals.insert("rc".into(), MirType::I64);

        let blocks = vec![
            MirBlock {
                label: "entry".into(),
                stmts: vec![MirStmt::Call {
                    dst: Some("turn_budget".into()),
                    callee: op_sym.clone().into(),
                    args: vec![
                        (C(Op::CoopTurnBudget as i64), MirType::I64),
                        (C(0), MirType::PtrI64),
                        (C(0), MirType::I64),
                        (C(0), MirType::I64),
                        (C(0), MirType::PtrI64),
                    ],
                }],
                term: MirTerminator::Jump("loop".into()),
            },
            MirBlock {
                label: "loop".into(),
                stmts: vec![MirStmt::Call {
                    dst: Some("slot_id".into()),
                    callee: op_sym.clone().into(),
                    args: vec![
                        (C(Op::GroupPopReady as i64), MirType::I64),
                        (C(0), MirType::PtrI64),
                        (C(0), MirType::I64),
                        (C(0), MirType::I64),
                        (C(0), MirType::PtrI64),
                    ],
                }],
                term: MirTerminator::BranchCmp {
                    lhs: Local("slot_id".into()),
                    cmp: MirCmp::Gt,
                    rhs: C(0),
                    then_bb: "poll".into(),
                    else_bb: "done".into(),
                },
            },
            MirBlock {
                label: "poll".into(),
                stmts: vec![
                    MirStmt::BinOp {
                        dst: "idx".into(),
                        op: MirBinOp::BitAnd,
                        lhs: Local("slot_id".into()),
                        rhs: C(SlotId::INDEX_MASK as i64),
                        nsw: false,
                    },
                    MirStmt::BinOp {
                        dst: "off".into(),
                        op: MirBinOp::Mul,
                        lhs: Local("idx".into()),
                        rhs: C((frame_words * 8) as i64),
                        nsw: false,
                    },
                    MirStmt::PtrOffset {
                        dst: "slot_ptr".into(),
                        base: "__frames".into(),
                        bytes: Local("off".into()),
                    },
                    MirStmt::Call {
                        dst: Some("status".into()),
                        callee: poll_fn.into(),
                        args: vec![
                            (Local("slot_ptr".into()), MirType::PtrI64),
                            (Local("turn_budget".into()), MirType::I64),
                        ],
                    },
                ],
                term: MirTerminator::BranchCmp {
                    lhs: Local("status".into()),
                    cmp: MirCmp::Eq,
                    rhs: C(TG_OK),
                    then_bb: "on_ok".into(),
                    else_bb: "check_err".into(),
                },
            },
            MirBlock {
                label: "on_ok".into(),
                stmts: vec![MirStmt::Call {
                    dst: Some("rc".into()),
                    callee: op_sym.clone().into(),
                    args: vec![
                        (C(Op::GroupCompleteOk as i64), MirType::I64),
                        (C(0), MirType::PtrI64),
                        (C(0), MirType::I64),
                        (Local("slot_id".into()), MirType::I64),
                        (C(0), MirType::PtrI64),
                    ],
                }],
                term: MirTerminator::Jump("loop".into()),
            },
            MirBlock {
                label: "check_err".into(),
                stmts: vec![],
                term: MirTerminator::BranchCmp {
                    lhs: Local("status".into()),
                    cmp: MirCmp::Eq,
                    rhs: C(TG_ERR),
                    then_bb: "on_err".into(),
                    else_bb: "loop".into(),
                },
            },
            MirBlock {
                label: "on_err".into(),
                stmts: vec![
                    MirStmt::Call {
                        dst: Some("rc".into()),
                        callee: op_sym.into(),
                        args: vec![
                            (C(Op::GroupCompleteErr as i64), MirType::I64),
                            (C(0), MirType::PtrI64),
                            (C(0), MirType::I64),
                            (Local("slot_id".into()), MirType::I64),
                            (C(0), MirType::PtrI64),
                        ],
                    },
                    MirStmt::Call {
                        dst: None,
                        callee: cancel_fn.into(),
                        args: vec![(Local("__frames".into()), MirType::PtrI64)],
                    },
                ],
                term: MirTerminator::Jump("loop".into()),
            },
            MirBlock {
                label: "done".into(),
                stmts: vec![],
                term: MirTerminator::Return,
            },
        ];
        self.index.helper_fns.insert(
            name.clone(),
            MirFn {
                name: name.clone(),
                export_name: name.clone(),
                params: vec![MirParam {
                    name: "__frames".into(),
                    ty: MirType::PtrI64,
                    readonly: false,
                    noalias: NoAliasJustification::None,
                }],
                ret_ty: MirType::Unit,
                locals,
                blocks,
                proven_verified: false,
                exported: false,
            },
        );
        name
    }

    fn lower_group_method(
        &mut self,
        receiver: &Expr,
        method: &str,
        args: &[CallArg],
    ) -> Result<LoweredVal, LowerError> {
        let _recv_val = self.lower_expr(receiver, None)?;
        let active = self
            .group_scope
            .as_ref()
            .and_then(|g| g.active.clone())
            .ok_or_else(|| err("TaskGroup method called outside an active dynamic group scope"))?;

        match method {
            "capacity" => Ok(LoweredVal::Scalar {
                op: self.group_rt_call(Op::GroupQuery, C(GROUP_QUERY_CAPACITY)),
                ty: ResolvedTy::Int(IntKind::I64),
            }),
            "live" => Ok(LoweredVal::Scalar {
                op: self.group_rt_call(Op::GroupQuery, C(GROUP_QUERY_LIVE)),
                ty: ResolvedTy::Int(IntKind::I64),
            }),
            "completed" => Ok(LoweredVal::Scalar {
                op: self.group_rt_call(Op::GroupQuery, C(GROUP_QUERY_COMPLETED)),
                ty: ResolvedTy::Int(IntKind::I64),
            }),
            "is_closed" => Ok(LoweredVal::Scalar {
                op: self.group_rt_call(Op::GroupQuery, C(GROUP_QUERY_IS_CLOSED)),
                ty: ResolvedTy::Int(IntKind::Bool),
            }),
            "is_failed" => Ok(LoweredVal::Scalar {
                op: self.group_rt_call(Op::GroupQuery, C(GROUP_QUERY_IS_FAILED)),
                ty: ResolvedTy::Int(IntKind::Bool),
            }),
            "frame_bytes" => Ok(LoweredVal::Scalar {
                op: self.group_rt_call(Op::GroupQuery, C(GROUP_QUERY_FRAME_BYTES)),
                ty: ResolvedTy::Int(IntKind::I64),
            }),
            "slot_bytes" => Ok(LoweredVal::Scalar {
                op: self.group_rt_call(Op::GroupQuery, C(GROUP_QUERY_SLOT_BYTES)),
                ty: ResolvedTy::Int(IntKind::I64),
            }),
            "shared_bytes" => Ok(LoweredVal::Scalar {
                op: self.group_rt_call(Op::GroupQuery, C(GROUP_QUERY_SHARED_BYTES)),
                ty: ResolvedTy::Int(IntKind::I64),
            }),
            "reserved_bytes" => Ok(LoweredVal::Scalar {
                op: self.group_rt_call(Op::GroupQuery, C(GROUP_QUERY_RESERVED_BYTES)),
                ty: ResolvedTy::Int(IntKind::I64),
            }),
            "budget_bytes" => Ok(LoweredVal::Scalar {
                op: self.group_rt_call(Op::GroupQuery, C(GROUP_QUERY_BUDGET_BYTES)),
                ty: ResolvedTy::Int(IntKind::I64),
            }),
            "close" => Ok(LoweredVal::Scalar {
                op: self.group_rt_call(Op::GroupClose, C(0)),
                ty: ResolvedTy::Int(IntKind::Bool),
            }),
            "cancel_all" => {
                let _ = self.group_rt_call(Op::GroupCancelAll, C(0));
                self.emit(MirStmt::Call {
                    dst: None,
                    callee: active.cancel_pending_fn.clone().into(),
                    args: vec![(Local(active.frames_base.clone()), MirType::PtrI64)],
                });
                Ok(LoweredVal::Scalar {
                    op: C(1),
                    ty: ResolvedTy::Int(IntKind::Bool),
                })
            }
            "try_reserve" => self.lower_group_try_reserve(),
            "reserve" => self.lower_group_reserve(&active),
            "release_permit" => {
                let [p_arg] = args else {
                    return Err(err("release_permit expects 1 argument"));
                };
                let permit_val = self.lower_expr(&p_arg.expr, None)?;
                let slot_id = self.permit_slot_id(&permit_val)?;
                let rc = self.group_rt_call(Op::GroupReleasePermit, slot_id);
                let ok = self.compare(rc, MirCmp::Eq, C(0));
                Ok(LoweredVal::Scalar {
                    op: ok,
                    ty: ResolvedTy::Int(IntKind::Bool),
                })
            }
            "spawn_reserved" => {
                let [p_arg, in_arg] = args else {
                    return Err(err("spawn_reserved expects (move permit, input)"));
                };
                let permit_val = self.lower_expr(&p_arg.expr, None)?;
                let slot_id = self.permit_slot_id(&permit_val)?;
                let in_val = self.lower_expr(&in_arg.expr, Some(&active.in_ty))?;
                let rc = self.emit_admit_into_slot(&active, slot_id, &in_val)?;
                let ok = self.compare(rc, MirCmp::Eq, C(0));
                Ok(LoweredVal::Scalar {
                    op: ok,
                    ty: ResolvedTy::Int(IntKind::Bool),
                })
            }
            "try_spawn" => {
                let [in_arg] = args else {
                    return Err(err("try_spawn expects 1 argument"));
                };
                let in_val = self.lower_expr(&in_arg.expr, Some(&active.in_ty))?;
                self.lower_group_try_spawn(&active, &in_val)
            }
            "spawn" => {
                let [in_arg] = args else {
                    return Err(err("spawn expects 1 argument"));
                };
                let in_val = self.lower_expr(&in_arg.expr, Some(&active.in_ty))?;
                self.lower_group_spawn_wait(&active, &in_val)
            }
            "try_next" => self.lower_group_try_next(&active),
            "next" => self.lower_group_next_wait(&active),
            "next_timeout" => {
                let [ms_arg] = args else {
                    return Err(err("next_timeout expects 1 argument (timeout_ms)"));
                };
                let ms_op = self.int_expr(&ms_arg.expr)?;
                self.lower_group_next_timeout(&active, ms_op)
            }
            "drain" => self.lower_group_drain(&active),
            _ => Err(err(format!("unknown TaskGroup method `{method}`"))),
        }
    }

    fn permit_slot_id(&mut self, permit_val: &LoweredVal) -> Result<MirOperand, LowerError> {
        match permit_val {
            LoweredVal::AggregatePtr { ptr_local, .. } => Ok(self.word(ptr_local, 0)),
            LoweredVal::Scalar { op, .. } => Ok(op.clone()),
            _ => Err(err("expected Permit value")),
        }
    }

    fn map_group_err_code(&mut self, code: MirOperand) -> MirOperand {
        let out = self.fresh_local("tg_gerr", MirType::I64);
        let b_full = self.fresh_bb("gerr_full");
        let c1 = self.fresh_bb("gerr_c1");
        let b_budget = self.fresh_bb("gerr_budget");
        let c1b = self.fresh_bb("gerr_c1b");
        let b_drain = self.fresh_bb("gerr_drain");
        let c2 = self.fresh_bb("gerr_c2");
        let b_closed = self.fresh_bb("gerr_closed");
        let c3 = self.fresh_bb("gerr_c3");
        let b_failed = self.fresh_bb("gerr_failed");
        let c4 = self.fresh_bb("gerr_c4");
        let b_cancelled = self.fresh_bb("gerr_cancelled");
        let b_other = self.fresh_bb("gerr_other");
        let done = self.fresh_bb("gerr_done");

        let is_full = self.compare(code.clone(), MirCmp::Eq, C(GROUP_ERR_FULL));
        self.branch(is_full, &b_full, &c1);
        self.start_block(b_full);
        self.emit(MirStmt::Assign {
            dst: out.clone(),
            val: C(GERR_FULL),
        });
        self.terminate(MirTerminator::Jump(done.clone()));

        self.start_block(c1);
        let is_budget = self.compare(code.clone(), MirCmp::Eq, C(GROUP_ERR_BUDGET_EXCEEDED));
        self.branch(is_budget, &b_budget, &c1b);
        self.start_block(b_budget);
        self.emit(MirStmt::Assign {
            dst: out.clone(),
            val: C(GERR_BUDGET_EXCEEDED),
        });
        self.terminate(MirTerminator::Jump(done.clone()));

        self.start_block(c1b);
        let is_drain = self.compare(code.clone(), MirCmp::Eq, C(GROUP_ERR_DRAIN_REQUIRED));
        self.branch(is_drain, &b_drain, &c2);
        self.start_block(b_drain);
        self.emit(MirStmt::Assign {
            dst: out.clone(),
            val: C(GERR_DRAIN_REQUIRED),
        });
        self.terminate(MirTerminator::Jump(done.clone()));

        self.start_block(c2);
        let is_closed = self.compare(code.clone(), MirCmp::Eq, C(GROUP_ERR_CLOSED));
        self.branch(is_closed, &b_closed, &c3);
        self.start_block(b_closed);
        self.emit(MirStmt::Assign {
            dst: out.clone(),
            val: C(GERR_CLOSED),
        });
        self.terminate(MirTerminator::Jump(done.clone()));

        self.start_block(c3);
        let is_failed = self.compare(code.clone(), MirCmp::Eq, C(GROUP_ERR_FAILED));
        self.branch(is_failed, &b_failed, &c4);
        self.start_block(b_failed);
        self.emit(MirStmt::Assign {
            dst: out.clone(),
            val: C(GERR_FAILED),
        });
        self.terminate(MirTerminator::Jump(done.clone()));

        self.start_block(c4);
        let is_cancel = self.compare(code, MirCmp::Eq, C(GROUP_ERR_CANCELLED));
        self.branch(is_cancel, &b_cancelled, &b_other);
        self.start_block(b_cancelled);
        self.emit(MirStmt::Assign {
            dst: out.clone(),
            val: C(GERR_CANCELLED),
        });
        self.terminate(MirTerminator::Jump(done.clone()));

        self.start_block(b_other);
        self.emit(MirStmt::Assign {
            dst: out.clone(),
            val: C(GERR_INVALID_CAPACITY),
        });
        self.terminate(MirTerminator::Jump(done.clone()));

        self.start_block(done);
        Local(out)
    }

    fn map_spawn_err_code(&mut self, code: MirOperand) -> MirOperand {
        let out = self.fresh_local("tg_serr", MirType::I64);
        let b_full = self.fresh_bb("serr_full");
        let c1 = self.fresh_bb("serr_c1");
        let b_budget = self.fresh_bb("serr_budget");
        let c1b = self.fresh_bb("serr_c1b");
        let b_drain = self.fresh_bb("serr_drain");
        let c2 = self.fresh_bb("serr_c2");
        let b_closed = self.fresh_bb("serr_closed");
        let c3 = self.fresh_bb("serr_c3");
        let b_failed = self.fresh_bb("serr_failed");
        let b_cancel = self.fresh_bb("serr_cancel");
        let done = self.fresh_bb("serr_done");

        let is_full = self.compare(code.clone(), MirCmp::Eq, C(GROUP_ERR_FULL));
        self.branch(is_full, &b_full, &c1);
        self.start_block(b_full);
        self.emit(MirStmt::Assign {
            dst: out.clone(),
            val: C(SERR_FULL),
        });
        self.terminate(MirTerminator::Jump(done.clone()));

        self.start_block(c1);
        let is_budget = self.compare(code.clone(), MirCmp::Eq, C(GROUP_ERR_BUDGET_EXCEEDED));
        self.branch(is_budget, &b_budget, &c1b);
        self.start_block(b_budget);
        self.emit(MirStmt::Assign {
            dst: out.clone(),
            val: C(SERR_BUDGET_EXCEEDED),
        });
        self.terminate(MirTerminator::Jump(done.clone()));

        self.start_block(c1b);
        let is_drain = self.compare(code.clone(), MirCmp::Eq, C(GROUP_ERR_DRAIN_REQUIRED));
        self.branch(is_drain, &b_drain, &c2);
        self.start_block(b_drain);
        self.emit(MirStmt::Assign {
            dst: out.clone(),
            val: C(SERR_DRAIN_REQUIRED),
        });
        self.terminate(MirTerminator::Jump(done.clone()));

        self.start_block(c2);
        let is_closed = self.compare(code.clone(), MirCmp::Eq, C(GROUP_ERR_CLOSED));
        self.branch(is_closed, &b_closed, &c3);
        self.start_block(b_closed);
        self.emit(MirStmt::Assign {
            dst: out.clone(),
            val: C(SERR_CLOSED),
        });
        self.terminate(MirTerminator::Jump(done.clone()));

        self.start_block(c3);
        let is_failed = self.compare(code, MirCmp::Eq, C(GROUP_ERR_FAILED));
        self.branch(is_failed, &b_failed, &b_cancel);
        self.start_block(b_failed);
        self.emit(MirStmt::Assign {
            dst: out.clone(),
            val: C(SERR_FAILED),
        });
        self.terminate(MirTerminator::Jump(done.clone()));

        self.start_block(b_cancel);
        self.emit(MirStmt::Assign {
            dst: out.clone(),
            val: C(SERR_CANCELLED),
        });
        self.terminate(MirTerminator::Jump(done.clone()));

        self.start_block(done);
        Local(out)
    }

    fn lower_group_try_reserve(&mut self) -> Result<LoweredVal, LowerError> {
        let permit_ty = ResolvedTy::Struct {
            name: "std__task__Permit".into(),
            type_args: vec![],
        };
        let err_ty = ResolvedTy::Enum {
            name: "std__task__GroupError".into(),
            type_args: vec![],
        };
        let res_ty = ResolvedTy::Enum {
            name: "Result".into(),
            type_args: vec![permit_ty, err_ty],
        };
        let out_ptr = self.alloc_aggregate("tg_resv", &res_ty)?;
        let raw = self.group_rt_call(Op::GroupReserve, C(0));
        let ok_bb = self.fresh_bb("tg_resv_ok");
        let err_bb = self.fresh_bb("tg_resv_err");
        let done_bb = self.fresh_bb("tg_resv_done");

        let is_ok = self.compare(raw.clone(), MirCmp::Gt, C(0));
        self.branch(is_ok, &ok_bb, &err_bb);

        self.start_block(ok_bb);
        self.put_word(&out_ptr, 0, C(1)); // Result::Ok
        self.put_word(&out_ptr, 1, raw.clone()); // Permit.slot
        self.terminate(MirTerminator::Jump(done_bb.clone()));

        self.start_block(err_bb);
        let mapped = self.map_group_err_code(raw);
        self.put_word(&out_ptr, 0, C(0)); // Result::Err
        self.put_word(&out_ptr, 1, mapped);
        self.terminate(MirTerminator::Jump(done_bb.clone()));

        self.start_block(done_bb);
        let owner = self.regions.scope_origin("the task group");
        self.regions.mark(&out_ptr, owner);
        Ok(LoweredVal::AggregatePtr {
            ptr_local: out_ptr,
            ty: res_ty,
        })
    }

    fn lower_group_reserve(&mut self, active: &ActiveGroup) -> Result<LoweredVal, LowerError> {
        let permit_ty = ResolvedTy::Struct {
            name: "std__task__Permit".into(),
            type_args: vec![],
        };
        let err_ty = ResolvedTy::Enum {
            name: "std__task__GroupError".into(),
            type_args: vec![],
        };
        let res_ty = ResolvedTy::Enum {
            name: "Result".into(),
            type_args: vec![permit_ty, err_ty],
        };
        let out_ptr = self.alloc_aggregate("tg_resv_wait", &res_ty)?;

        let loop_bb = self.fresh_bb("tg_rw_loop");
        let try_bb = self.fresh_bb("tg_rw_try");
        let ok_bb = self.fresh_bb("tg_rw_ok");
        let check_full_bb = self.fresh_bb("tg_rw_check_full");
        let wait_bb = self.fresh_bb("tg_rw_wait");
        let err_bb = self.fresh_bb("tg_rw_err");
        let done_bb = self.fresh_bb("tg_rw_done");

        self.terminate(MirTerminator::Jump(loop_bb.clone()));

        self.start_block(loop_bb.clone());
        // Always drive ready children first so progress happens even when full.
        self.emit(MirStmt::Call {
            dst: None,
            callee: active.poll_ready_fn.clone().into(),
            args: vec![(Local(active.frames_base.clone()), MirType::PtrI64)],
        });
        let st = self.group_rt_call(Op::GroupQuery, C(GROUP_QUERY_RESERVE_STATUS));
        let has_space = self.compare(st.clone(), MirCmp::Eq, C(0));
        self.branch(has_space, &try_bb, &check_full_bb);

        self.start_block(try_bb);
        let raw = self.group_rt_call(Op::GroupReserve, C(0));
        let is_ok = self.compare(raw.clone(), MirCmp::Gt, C(0));
        self.branch(is_ok, &ok_bb, &check_full_bb);

        self.start_block(ok_bb);
        self.put_word(&out_ptr, 0, C(1));
        self.put_word(&out_ptr, 1, raw);
        self.terminate(MirTerminator::Jump(done_bb.clone()));

        self.start_block(check_full_bb);
        // Only wait when status == GROUP_ERR_FULL (all slots busy running, 0 completions ready).
        // When completions are waiting (GROUP_ERR_DRAIN_REQUIRED) or Closed/Failed/Cancelled, return immediately!
        let is_running_full = self.compare(st.clone(), MirCmp::Eq, C(GROUP_ERR_FULL));
        self.branch(is_running_full, &wait_bb, &err_bb);

        self.start_block(wait_bb);
        self.emit_group_wait_or_park(active);
        self.terminate(MirTerminator::Jump(loop_bb));

        self.start_block(err_bb);
        let mapped = self.map_group_err_code(st);
        self.put_word(&out_ptr, 0, C(0));
        self.put_word(&out_ptr, 1, mapped);
        self.terminate(MirTerminator::Jump(done_bb.clone()));

        self.start_block(done_bb);
        let owner = self.regions.scope_origin("the task group");
        self.regions.mark(&out_ptr, owner);
        Ok(LoweredVal::AggregatePtr {
            ptr_local: out_ptr,
            ty: res_ty,
        })
    }

    /// Admits `in_val` into `slot_id`. Returns `0` on success or a negative error code on refusal
    /// (after rolling back the reserved slot permit atomically).
    fn emit_admit_into_slot(
        &mut self,
        active: &ActiveGroup,
        slot_id: MirOperand,
        in_val: &LoweredVal,
    ) -> Result<MirOperand, LowerError> {
        let slot_ptr =
            self.slot_frame_ptr(&active.frames_base, slot_id.clone(), active.frame_words);
        // Reset pc = 0 and copy optional ctx + input into the disjoint slot frame.
        self.put_word(&slot_ptr, 0, C(0));
        if let Some(cv) = &active.ctx_local {
            self.store_val_into_words(cv, &slot_ptr, active.ctx_off)?;
        }
        self.store_val_into_words(in_val, &slot_ptr, active.in_off)?;

        // For persistent-executor-backed groups, submit the slot frame to the executor first;
        // on queue-full/closed/spawn-failed, release the reserved permit atomically and return
        // the negative executor error code.
        if let Some((exec_id_local, worker_fn)) = &active.executor {
            let out_rc = self.fresh_local("tg_exec_admit_rc", MirType::I64);
            let sub_rc = self.fresh_local("tg_exec_sub_rc", MirType::I64);
            self.emit(MirStmt::ExecutorSubmit {
                dst: sub_rc.clone(),
                exec_id: Local(exec_id_local.clone()),
                slot_id: slot_id.clone(),
                worker_fn: worker_fn.clone(),
                frame: slot_ptr,
            });
            let sub_ok = self.compare(Local(sub_rc.clone()), MirCmp::Eq, C(0));
            let spawn_bb = self.fresh_bb("tg_exec_sub_ok");
            let fail_bb = self.fresh_bb("tg_exec_sub_fail");
            let done_bb = self.fresh_bb("tg_exec_sub_done");
            self.branch(sub_ok, &spawn_bb, &fail_bb);

            self.start_block(spawn_bb);
            let rc = self.group_rt_call(Op::GroupSpawnReserved, slot_id.clone());
            self.emit(MirStmt::Assign {
                dst: out_rc.clone(),
                val: rc,
            });
            self.terminate(MirTerminator::Jump(done_bb.clone()));

            self.start_block(fail_bb);
            let _ = self.group_rt_call(Op::GroupReleasePermit, slot_id);
            self.emit(MirStmt::Assign {
                dst: out_rc.clone(),
                val: Local(sub_rc),
            });
            self.terminate(MirTerminator::Jump(done_bb.clone()));

            self.start_block(done_bb);
            return Ok(Local(out_rc));
        }

        // For uniquely owned connection handles, transfer handle ownership from the producer
        // to this reserved slot (and re-owner in Network to `slot_ptr`). If transfer fails at
        // runtime, release the reserved slot atomically and report error.
        if active.in_is_conn_handle {
            let out_rc = self.fresh_local("tg_admit_rc", MirType::I64);
            let handle_word = self.fresh_local("tg_conn_id", MirType::PtrI64);
            self.emit(MirStmt::PtrOffset {
                dst: handle_word.clone(),
                base: slot_ptr.clone(),
                bytes: C((active.in_off * 8) as i64),
            });
            let reown_rc = self.group_rt_call_with_owner(
                Op::GroupReownHandle,
                Local(handle_word),
                C(8),
                slot_id.clone(),
                Local(slot_ptr),
            );
            let reown_ok = self.compare(reown_rc.clone(), MirCmp::Eq, C(0));
            let spawn_bb = self.fresh_bb("tg_reown_ok");
            let fail_bb = self.fresh_bb("tg_reown_fail");
            let done_bb = self.fresh_bb("tg_reown_done");
            self.branch(reown_ok, &spawn_bb, &fail_bb);

            self.start_block(spawn_bb);
            let rc = self.group_rt_call(Op::GroupSpawnReserved, slot_id.clone());
            self.emit(MirStmt::Assign {
                dst: out_rc.clone(),
                val: rc,
            });
            self.terminate(MirTerminator::Jump(done_bb.clone()));

            self.start_block(fail_bb);
            let _ = self.group_rt_call(Op::GroupReleasePermit, slot_id);
            self.emit(MirStmt::Assign {
                dst: out_rc.clone(),
                val: reown_rc,
            });
            self.terminate(MirTerminator::Jump(done_bb.clone()));

            self.start_block(done_bb);
            return Ok(Local(out_rc));
        }

        Ok(self.group_rt_call(Op::GroupSpawnReserved, slot_id))
    }

    fn map_exec_admit_err(&mut self, code: MirOperand) -> MirOperand {
        let out = self.fresh_local("tg_exec_serr", MirType::I64);
        let b_full = self.fresh_bb("eserr_full");
        let c1 = self.fresh_bb("eserr_c1");
        let b_closed = self.fresh_bb("eserr_closed");
        let b_failed = self.fresh_bb("eserr_failed");
        let done = self.fresh_bb("eserr_done");

        let is_full = self.compare(code.clone(), MirCmp::Eq, C(EXEC_ERR_QUEUE_FULL));
        self.branch(is_full, &b_full, &c1);
        self.start_block(b_full);
        self.emit(MirStmt::Assign {
            dst: out.clone(),
            val: C(SERR_FULL),
        });
        self.terminate(MirTerminator::Jump(done.clone()));

        self.start_block(c1);
        let is_closed = self.compare(code, MirCmp::Eq, C(EXEC_ERR_CLOSED));
        self.branch(is_closed, &b_closed, &b_failed);
        self.start_block(b_closed);
        self.emit(MirStmt::Assign {
            dst: out.clone(),
            val: C(SERR_CLOSED),
        });
        self.terminate(MirTerminator::Jump(done.clone()));

        self.start_block(b_failed);
        self.emit(MirStmt::Assign {
            dst: out.clone(),
            val: C(SERR_FAILED),
        });
        self.terminate(MirTerminator::Jump(done.clone()));

        self.start_block(done);
        Local(out)
    }

    fn lower_group_try_spawn(
        &mut self,
        active: &ActiveGroup,
        in_val: &LoweredVal,
    ) -> Result<LoweredVal, LowerError> {
        let spawn_err_ty = ResolvedTy::Enum {
            name: "std__task__SpawnError".into(),
            type_args: vec![active.in_ty.clone()],
        };
        let res_ty = ResolvedTy::Enum {
            name: "Result".into(),
            type_args: vec![ResolvedTy::Int(IntKind::Bool), spawn_err_ty],
        };
        let out_ptr = self.alloc_aggregate("tg_tryspawn", &res_ty)?;

        let raw = self.group_rt_call(Op::GroupReserve, C(0));
        let ok_bb = self.fresh_bb("tg_ts_ok");
        let admit_ok_bb = self.fresh_bb("tg_ts_admit_ok");
        let admit_err_bb = self.fresh_bb("tg_ts_admit_err");
        let err_bb = self.fresh_bb("tg_ts_err");
        let done_bb = self.fresh_bb("tg_ts_done");

        let is_ok = self.compare(raw.clone(), MirCmp::Gt, C(0));
        self.branch(is_ok, &ok_bb, &err_bb);

        self.start_block(ok_bb);
        let admit_rc = self.emit_admit_into_slot(active, raw.clone(), in_val)?;
        let admitted = self.compare(admit_rc.clone(), MirCmp::Eq, C(0));
        if active.executor.is_some() {
            self.branch(admitted, &admit_ok_bb, &admit_err_bb);

            self.start_block(admit_ok_bb);
            self.put_word(&out_ptr, 0, C(1)); // Result::Ok(true)
            self.put_word(&out_ptr, 1, C(1));
            self.terminate(MirTerminator::Jump(done_bb.clone()));

            self.start_block(admit_err_bb);
            let serr_tag = self.map_exec_admit_err(admit_rc);
            self.put_word(&out_ptr, 0, C(0)); // Result::Err(SpawnError)
            self.put_word(&out_ptr, 1, serr_tag);
            self.store_val_into_words(in_val, &out_ptr, 2)?;
            self.terminate(MirTerminator::Jump(done_bb.clone()));
        } else {
            self.put_word(&out_ptr, 0, C(1)); // Result::Ok(admitted)
            self.put_word(&out_ptr, 1, admitted);
            self.terminate(MirTerminator::Jump(done_bb.clone()));
        }

        self.start_block(err_bb);
        let serr_tag = self.map_spawn_err_code(raw);
        self.put_word(&out_ptr, 0, C(0)); // Result::Err(SpawnError)
        self.put_word(&out_ptr, 1, serr_tag); // SpawnError variant tag
        self.store_val_into_words(in_val, &out_ptr, 2)?; // return unadmitted input untouched!
        self.terminate(MirTerminator::Jump(done_bb.clone()));

        self.start_block(done_bb);
        Ok(LoweredVal::AggregatePtr {
            ptr_local: out_ptr,
            ty: res_ty,
        })
    }

    fn lower_group_spawn_wait(
        &mut self,
        active: &ActiveGroup,
        in_val: &LoweredVal,
    ) -> Result<LoweredVal, LowerError> {
        let spawn_err_ty = ResolvedTy::Enum {
            name: "std__task__SpawnError".into(),
            type_args: vec![active.in_ty.clone()],
        };
        let res_ty = ResolvedTy::Enum {
            name: "Result".into(),
            type_args: vec![ResolvedTy::Int(IntKind::Bool), spawn_err_ty],
        };
        let out_ptr = self.alloc_aggregate("tg_spawnwait", &res_ty)?;

        let loop_bb = self.fresh_bb("tg_sw_loop");
        let try_bb = self.fresh_bb("tg_sw_try");
        let ok_bb = self.fresh_bb("tg_sw_ok");
        let admit_ok_bb = self.fresh_bb("tg_sw_admit_ok");
        let admit_err_bb = self.fresh_bb("tg_sw_admit_err");
        let admit_fail_bb = self.fresh_bb("tg_sw_admit_fail");
        let check_full_bb = self.fresh_bb("tg_sw_check");
        let wait_bb = self.fresh_bb("tg_sw_wait");
        let err_bb = self.fresh_bb("tg_sw_err");
        let done_bb = self.fresh_bb("tg_sw_done");

        self.terminate(MirTerminator::Jump(loop_bb.clone()));

        self.start_block(loop_bb.clone());
        self.emit(MirStmt::Call {
            dst: None,
            callee: active.poll_ready_fn.clone().into(),
            args: vec![(Local(active.frames_base.clone()), MirType::PtrI64)],
        });
        let st = self.group_rt_call(Op::GroupQuery, C(GROUP_QUERY_RESERVE_STATUS));
        let has_space = self.compare(st.clone(), MirCmp::Eq, C(0));
        self.branch(has_space, &try_bb, &check_full_bb);

        self.start_block(try_bb);
        let raw = self.group_rt_call(Op::GroupReserve, C(0));
        let is_ok = self.compare(raw.clone(), MirCmp::Gt, C(0));
        self.branch(is_ok, &ok_bb, &check_full_bb);

        self.start_block(ok_bb);
        let admit_rc = self.emit_admit_into_slot(active, raw, in_val)?;
        let admitted = self.compare(admit_rc.clone(), MirCmp::Eq, C(0));
        if active.executor.is_some() {
            self.branch(admitted, &admit_ok_bb, &admit_err_bb);

            self.start_block(admit_ok_bb);
            self.put_word(&out_ptr, 0, C(1));
            self.put_word(&out_ptr, 1, C(1));
            self.terminate(MirTerminator::Jump(done_bb.clone()));

            self.start_block(admit_err_bb);
            let is_qfull = self.compare(admit_rc.clone(), MirCmp::Eq, C(EXEC_ERR_QUEUE_FULL));
            self.branch(is_qfull, &wait_bb, &admit_fail_bb);

            self.start_block(admit_fail_bb);
            let serr_tag = self.map_exec_admit_err(admit_rc);
            self.put_word(&out_ptr, 0, C(0));
            self.put_word(&out_ptr, 1, serr_tag);
            self.store_val_into_words(in_val, &out_ptr, 2)?;
            self.terminate(MirTerminator::Jump(done_bb.clone()));
        } else {
            self.put_word(&out_ptr, 0, C(1));
            self.put_word(&out_ptr, 1, admitted);
            self.terminate(MirTerminator::Jump(done_bb.clone()));
        }

        self.start_block(check_full_bb);
        let is_running_full = self.compare(st.clone(), MirCmp::Eq, C(GROUP_ERR_FULL));
        self.branch(is_running_full, &wait_bb, &err_bb);

        self.start_block(wait_bb);
        self.emit_group_wait_or_park(active);
        self.terminate(MirTerminator::Jump(loop_bb));

        self.start_block(err_bb);
        let serr_tag = self.map_spawn_err_code(st);
        self.put_word(&out_ptr, 0, C(0));
        self.put_word(&out_ptr, 1, serr_tag);
        self.store_val_into_words(in_val, &out_ptr, 2)?;
        self.terminate(MirTerminator::Jump(done_bb.clone()));

        self.start_block(done_bb);
        Ok(LoweredVal::AggregatePtr {
            ptr_local: out_ptr,
            ty: res_ty,
        })
    }

    fn lower_group_try_next(&mut self, active: &ActiveGroup) -> Result<LoweredVal, LowerError> {
        let opt_ty = ResolvedTy::Enum {
            name: "Option".into(),
            type_args: vec![active.out_ty.clone()],
        };
        let next_err_ty = ResolvedTy::Enum {
            name: "std__task__NextError".into(),
            type_args: vec![active.err_ty.clone()],
        };
        let res_ty = ResolvedTy::Enum {
            name: "Result".into(),
            type_args: vec![opt_ty, next_err_ty],
        };
        let out_ptr = self.alloc_aggregate("tg_trynext", &res_ty)?;

        // Poll any immediately ready tasks without blocking.
        self.emit(MirStmt::Call {
            dst: None,
            callee: active.poll_ready_fn.clone().into(),
            args: vec![(Local(active.frames_base.clone()), MirType::PtrI64)],
        });
        let raw = self.group_rt_call(Op::GroupPopNext, C(0));

        let got_slot_bb = self.fresh_bb("tg_tn_slot");
        let check_err_bb = self.fresh_bb("tg_tn_chkerr");
        let failed_bb = self.fresh_bb("tg_tn_failed");
        let check_empty_bb = self.fresh_bb("tg_tn_chkempty");
        let empty_bb = self.fresh_bb("tg_tn_empty");
        let none_bb = self.fresh_bb("tg_tn_none");
        let done_bb = self.fresh_bb("tg_tn_done");

        let is_slot = self.compare(raw.clone(), MirCmp::Gt, C(0));
        self.branch(is_slot, &got_slot_bb, &check_err_bb);

        self.start_block(got_slot_bb);
        let slot_ptr = self.slot_frame_ptr(&active.frames_base, raw.clone(), active.frame_words);
        let ok_val = self.load_val_from_words(&slot_ptr, active.out_off + 1, &active.out_ty)?;
        let _ = self.group_rt_call(Op::GroupReclaimSlot, raw.clone());
        self.put_word(&out_ptr, 0, C(1)); // Result::Ok
        self.put_word(&out_ptr, 1, C(1)); // Option::Some
        self.store_val_into_words(&ok_val, &out_ptr, 2)?;
        self.terminate(MirTerminator::Jump(done_bb.clone()));

        self.start_block(check_err_bb);
        let is_fail = self.compare(raw.clone(), MirCmp::Eq, C(GROUP_ERR_FAILED));
        self.branch(is_fail, &failed_bb, &check_empty_bb);

        self.start_block(failed_bb);
        let err_slot = self.group_rt_call(Op::GroupTakeErrorSlot, C(0));
        let err_slot_ptr =
            self.slot_frame_ptr(&active.frames_base, err_slot.clone(), active.frame_words);
        let err_val =
            self.load_val_from_words(&err_slot_ptr, active.out_off + 1, &active.err_ty)?;
        let _ = self.group_rt_call(Op::GroupReclaimSlot, err_slot);
        self.put_word(&out_ptr, 0, C(0)); // Result::Err
        self.put_word(&out_ptr, 1, C(NERR_FAILED)); // NextError::NextFailed
        self.store_val_into_words(&err_val, &out_ptr, 2)?;
        self.terminate(MirTerminator::Jump(done_bb.clone()));

        self.start_block(check_empty_bb);
        let is_empty = self.compare(raw, MirCmp::Eq, C(GROUP_ERR_EMPTY));
        self.branch(is_empty, &empty_bb, &none_bb);

        self.start_block(empty_bb);
        self.put_word(&out_ptr, 0, C(0)); // Result::Err
        self.put_word(&out_ptr, 1, C(NERR_EMPTY)); // NextError::NextEmpty
        self.terminate(MirTerminator::Jump(done_bb.clone()));

        self.start_block(none_bb);
        self.put_word(&out_ptr, 0, C(1)); // Result::Ok
        self.put_word(&out_ptr, 1, C(0)); // Option::None
        self.terminate(MirTerminator::Jump(done_bb.clone()));

        self.start_block(done_bb);
        Ok(LoweredVal::AggregatePtr {
            ptr_local: out_ptr,
            ty: res_ty,
        })
    }

    fn lower_group_next_wait(&mut self, active: &ActiveGroup) -> Result<LoweredVal, LowerError> {
        let opt_ty = ResolvedTy::Enum {
            name: "Option".into(),
            type_args: vec![active.out_ty.clone()],
        };
        let res_ty = ResolvedTy::Enum {
            name: "Result".into(),
            type_args: vec![opt_ty, active.err_ty.clone()],
        };
        let out_ptr = self.alloc_aggregate("tg_next", &res_ty)?;

        let loop_bb = self.fresh_bb("tg_nx_loop");
        let got_slot_bb = self.fresh_bb("tg_nx_slot");
        let check_err_bb = self.fresh_bb("tg_nx_chkerr");
        let failed_bb = self.fresh_bb("tg_nx_failed");
        let check_empty_bb = self.fresh_bb("tg_nx_chkempty");
        let wait_bb = self.fresh_bb("tg_nx_wait");
        let none_bb = self.fresh_bb("tg_nx_none");
        let done_bb = self.fresh_bb("tg_nx_done");

        self.terminate(MirTerminator::Jump(loop_bb.clone()));

        self.start_block(loop_bb.clone());
        self.emit(MirStmt::Call {
            dst: None,
            callee: active.poll_ready_fn.clone().into(),
            args: vec![(Local(active.frames_base.clone()), MirType::PtrI64)],
        });
        let raw = self.group_rt_call(Op::GroupPopNext, C(0));
        let is_slot = self.compare(raw.clone(), MirCmp::Gt, C(0));
        self.branch(is_slot, &got_slot_bb, &check_err_bb);

        self.start_block(got_slot_bb);
        let slot_ptr = self.slot_frame_ptr(&active.frames_base, raw.clone(), active.frame_words);
        let ok_val = self.load_val_from_words(&slot_ptr, active.out_off + 1, &active.out_ty)?;
        let _ = self.group_rt_call(Op::GroupReclaimSlot, raw.clone());
        self.put_word(&out_ptr, 0, C(1)); // Result::Ok
        self.put_word(&out_ptr, 1, C(1)); // Option::Some
        self.store_val_into_words(&ok_val, &out_ptr, 2)?;
        self.terminate(MirTerminator::Jump(done_bb.clone()));

        self.start_block(check_err_bb);
        let is_fail = self.compare(raw.clone(), MirCmp::Eq, C(GROUP_ERR_FAILED));
        self.branch(is_fail, &failed_bb, &check_empty_bb);

        self.start_block(failed_bb);
        let err_slot = self.group_rt_call(Op::GroupTakeErrorSlot, C(0));
        let err_slot_ptr =
            self.slot_frame_ptr(&active.frames_base, err_slot.clone(), active.frame_words);
        let err_val =
            self.load_val_from_words(&err_slot_ptr, active.out_off + 1, &active.err_ty)?;
        let _ = self.group_rt_call(Op::GroupReclaimSlot, err_slot);
        self.put_word(&out_ptr, 0, C(0)); // Result::Err(first_error)
        self.store_val_into_words(&err_val, &out_ptr, 1)?;
        self.terminate(MirTerminator::Jump(done_bb.clone()));

        self.start_block(check_empty_bb);
        let is_empty = self.compare(raw, MirCmp::Eq, C(GROUP_ERR_EMPTY));
        self.branch(is_empty, &wait_bb, &none_bb);

        self.start_block(wait_bb);
        self.emit_group_wait_or_park(active);
        self.terminate(MirTerminator::Jump(loop_bb));

        self.start_block(none_bb);
        self.put_word(&out_ptr, 0, C(1)); // Result::Ok
        self.put_word(&out_ptr, 1, C(0)); // Option::None
        self.terminate(MirTerminator::Jump(done_bb.clone()));

        self.start_block(done_bb);
        Ok(LoweredVal::AggregatePtr {
            ptr_local: out_ptr,
            ty: res_ty,
        })
    }

    fn lower_group_next_timeout(
        &mut self,
        active: &ActiveGroup,
        timeout_ms: MirOperand,
    ) -> Result<LoweredVal, LowerError> {
        let opt_ty = ResolvedTy::Enum {
            name: "Option".into(),
            type_args: vec![active.out_ty.clone()],
        };
        let res_ty = ResolvedTy::Enum {
            name: "Result".into(),
            type_args: vec![opt_ty, active.err_ty.clone()],
        };
        let out_ptr = self.alloc_aggregate("tg_next_to", &res_ty)?;
        let waited = self.fresh_local("tg_nxto_waited", MirType::I64);
        self.emit(MirStmt::Assign {
            dst: waited.clone(),
            val: C(0),
        });

        let loop_bb = self.fresh_bb("tg_nxto_loop");
        let got_slot_bb = self.fresh_bb("tg_nxto_slot");
        let check_err_bb = self.fresh_bb("tg_nxto_chkerr");
        let failed_bb = self.fresh_bb("tg_nxto_failed");
        let check_empty_bb = self.fresh_bb("tg_nxto_chkempty");
        let wait_bb = self.fresh_bb("tg_nxto_wait");
        let none_bb = self.fresh_bb("tg_nxto_none");
        let done_bb = self.fresh_bb("tg_nxto_done");

        self.terminate(MirTerminator::Jump(loop_bb.clone()));

        self.start_block(loop_bb.clone());
        self.emit(MirStmt::Call {
            dst: None,
            callee: active.poll_ready_fn.clone().into(),
            args: vec![(Local(active.frames_base.clone()), MirType::PtrI64)],
        });
        let raw = self.group_rt_call(Op::GroupPopNext, C(0));
        let is_slot = self.compare(raw.clone(), MirCmp::Gt, C(0));
        self.branch(is_slot, &got_slot_bb, &check_err_bb);

        self.start_block(got_slot_bb);
        let slot_ptr = self.slot_frame_ptr(&active.frames_base, raw.clone(), active.frame_words);
        let ok_val = self.load_val_from_words(&slot_ptr, active.out_off + 1, &active.out_ty)?;
        let _ = self.group_rt_call(Op::GroupReclaimSlot, raw.clone());
        self.put_word(&out_ptr, 0, C(1)); // Result::Ok
        self.put_word(&out_ptr, 1, C(1)); // Option::Some
        self.store_val_into_words(&ok_val, &out_ptr, 2)?;
        self.terminate(MirTerminator::Jump(done_bb.clone()));

        self.start_block(check_err_bb);
        let is_fail = self.compare(raw.clone(), MirCmp::Eq, C(GROUP_ERR_FAILED));
        self.branch(is_fail, &failed_bb, &check_empty_bb);

        self.start_block(failed_bb);
        let err_slot = self.group_rt_call(Op::GroupTakeErrorSlot, C(0));
        let err_slot_ptr =
            self.slot_frame_ptr(&active.frames_base, err_slot.clone(), active.frame_words);
        let err_val =
            self.load_val_from_words(&err_slot_ptr, active.out_off + 1, &active.err_ty)?;
        let _ = self.group_rt_call(Op::GroupReclaimSlot, err_slot);
        self.put_word(&out_ptr, 0, C(0)); // Result::Err(first_error)
        self.store_val_into_words(&err_val, &out_ptr, 1)?;
        self.terminate(MirTerminator::Jump(done_bb.clone()));

        self.start_block(check_empty_bb);
        let is_empty = self.compare(raw, MirCmp::Eq, C(GROUP_ERR_EMPTY));
        let not_waited = self.compare(Local(waited.clone()), MirCmp::Eq, C(0));
        let pos_timeout = self.compare(timeout_ms.clone(), MirCmp::Gt, C(0));
        let can_wait1 = self.math(MirBinOp::BitAnd, is_empty, not_waited);
        let can_wait = self.math(MirBinOp::BitAnd, can_wait1, pos_timeout);
        self.branch(can_wait, &wait_bb, &none_bb);

        self.start_block(wait_bb);
        self.emit(MirStmt::Assign {
            dst: waited,
            val: C(1),
        });
        self.emit_group_wait_or_park_with_timeout(active, timeout_ms);
        self.terminate(MirTerminator::Jump(loop_bb));

        self.start_block(none_bb);
        self.put_word(&out_ptr, 0, C(1)); // Result::Ok
        self.put_word(&out_ptr, 1, C(0)); // Option::None
        self.terminate(MirTerminator::Jump(done_bb.clone()));

        self.start_block(done_bb);
        Ok(LoweredVal::AggregatePtr {
            ptr_local: out_ptr,
            ty: res_ty,
        })
    }

    fn lower_group_drain(&mut self, active: &ActiveGroup) -> Result<LoweredVal, LowerError> {
        let res_ty = ResolvedTy::Enum {
            name: "Result".into(),
            type_args: vec![ResolvedTy::Int(IntKind::I64), active.err_ty.clone()],
        };
        let out_ptr = self.alloc_aggregate("tg_drain", &res_ty)?;
        let count_local = self.fresh_local("tg_drain_cnt", MirType::I64);
        self.emit(MirStmt::Assign {
            dst: count_local.clone(),
            val: C(0),
        });
        let _ = self.group_rt_call(Op::GroupClose, C(0));

        let loop_bb = self.fresh_bb("tg_dr_loop");
        let got_slot_bb = self.fresh_bb("tg_dr_slot");
        let check_err_bb = self.fresh_bb("tg_dr_chkerr");
        let failed_bb = self.fresh_bb("tg_dr_failed");
        let check_empty_bb = self.fresh_bb("tg_dr_chkempty");
        let wait_bb = self.fresh_bb("tg_dr_wait");
        let ok_done_bb = self.fresh_bb("tg_dr_ok");
        let done_bb = self.fresh_bb("tg_dr_done");

        self.terminate(MirTerminator::Jump(loop_bb.clone()));

        self.start_block(loop_bb.clone());
        self.emit(MirStmt::Call {
            dst: None,
            callee: active.poll_ready_fn.clone().into(),
            args: vec![(Local(active.frames_base.clone()), MirType::PtrI64)],
        });
        let raw = self.group_rt_call(Op::GroupPopNext, C(0));
        let is_slot = self.compare(raw.clone(), MirCmp::Gt, C(0));
        self.branch(is_slot, &got_slot_bb, &check_err_bb);

        self.start_block(got_slot_bb);
        let _ = self.group_rt_call(Op::GroupReclaimSlot, raw.clone());
        let inc = self.math(MirBinOp::Add, Local(count_local.clone()), C(1));
        self.emit(MirStmt::Assign {
            dst: count_local.clone(),
            val: inc,
        });
        self.terminate(MirTerminator::Jump(loop_bb.clone()));

        self.start_block(check_err_bb);
        let is_fail = self.compare(raw.clone(), MirCmp::Eq, C(GROUP_ERR_FAILED));
        self.branch(is_fail, &failed_bb, &check_empty_bb);

        self.start_block(failed_bb);
        let err_slot = self.group_rt_call(Op::GroupTakeErrorSlot, C(0));
        let err_slot_ptr =
            self.slot_frame_ptr(&active.frames_base, err_slot.clone(), active.frame_words);
        let err_val =
            self.load_val_from_words(&err_slot_ptr, active.out_off + 1, &active.err_ty)?;
        let _ = self.group_rt_call(Op::GroupReclaimSlot, err_slot);
        self.put_word(&out_ptr, 0, C(0));
        self.store_val_into_words(&err_val, &out_ptr, 1)?;
        self.terminate(MirTerminator::Jump(done_bb.clone()));

        self.start_block(check_empty_bb);
        let is_empty = self.compare(raw, MirCmp::Eq, C(GROUP_ERR_EMPTY));
        self.branch(is_empty, &wait_bb, &ok_done_bb);

        self.start_block(wait_bb);
        self.emit_group_wait_or_park(active);
        self.terminate(MirTerminator::Jump(loop_bb));

        self.start_block(ok_done_bb);
        self.put_word(&out_ptr, 0, C(1));
        self.put_word(&out_ptr, 1, Local(count_local));
        self.terminate(MirTerminator::Jump(done_bb.clone()));

        self.start_block(done_bb);
        Ok(LoweredVal::AggregatePtr {
            ptr_local: out_ptr,
            ty: res_ty,
        })
    }
}

fn infer_resolved_subst(
    pattern: &TypeExpr,
    actual: &ResolvedTy,
    generics: &[String],
    out: &mut BTreeMap<String, ResolvedTy>,
) {
    if let TypeKind::Named { path, args, .. } = &pattern.kind {
        if path.segments.len() == 1 && generics.iter().any(|g| g == path.last_ident()) {
            out.entry(path.last_ident().to_string())
                .or_insert_with(|| actual.clone());
            return;
        }
        let actual_args: &[ResolvedTy] = match actual {
            ResolvedTy::Struct { type_args, .. } | ResolvedTy::Enum { type_args, .. } => type_args,
            ResolvedTy::Tuple(ts) => ts,
            _ => &[],
        };
        for (a, act) in args
            .iter()
            .filter_map(|a| match a {
                TypeArg::Type(t) => Some(t),
                _ => None,
            })
            .zip(actual_args.iter())
        {
            infer_resolved_subst(a, act, generics, out);
        }
    }
}

impl<'a> FnLowerer<'a> {
    /// A lowerer for a coroutine `name(__frame, __cancel)` that returns one of the `TG_` codes.
    pub(super) fn coroutine(
        index: &'a mut WorkspaceIndex,
        name: &str,
        variant_heads: BTreeMap<(usize, usize), String>,
    ) -> Self {
        FnLowerer {
            index,
            channel_library: false,
            std_code: false,
            variant_heads,
            capture_context: name.into(),
            subst: BTreeMap::new(),
            task: None,
            inline: Vec::new(),
            group_scope: None,
            ret_ty: ResolvedTy::Int(IntKind::I64),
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
            loop_stack: Vec::new(),
        }
    }

    /// Starts the body of a coroutine. `budget` is what's left of the task's turn, or `None` if
    /// the coroutine can't wait.
    pub(super) fn open_coroutine(&mut self, budget: Option<MirOperand>) {
        self.locals.insert("__tg_pc".into(), MirType::I64);
        let budgeted = budget.is_some();
        if let Some(val) = budget {
            self.locals.insert("__coop_rem".into(), MirType::I64);
            self.emit(MirStmt::Assign {
                dst: "__coop_rem".into(),
                val,
            });
        }

        // Entry block: dispatch on pc == 0 && cancel >= 0 -> tg_init, else tg_resume_reload
        let pc_val = self.word("__frame", 0);
        self.emit(MirStmt::Assign {
            dst: "__tg_pc".into(),
            val: pc_val.clone(),
        });
        let pc_is_zero = self.compare(pc_val, MirCmp::Eq, C(0));
        let not_cancel = self.compare(Local("__cancel".into()), MirCmp::Ge, C(0));
        let fresh_start = self.math(MirBinOp::BitAnd, pc_is_zero, not_cancel);
        self.branch(fresh_start, "tg_init", "tg_resume_reload");

        // `lift_coroutine_frame` fills these two blocks.
        self.start_block("tg_init".into());
        self.terminate(MirTerminator::Jump("tg_start".into()));
        self.start_block("tg_resume_reload".into());
        self.terminate(MirTerminator::Jump("tg_dispatch".into()));

        self.start_block("tg_start".into());
        self.regions.scopes.push(None);
        self.regions.file_owners.push(Vec::new());
        self.task = Some(scope::Child {
            pc: "__tg_pc".into(),
            dispatch: "tg_dispatch".into(),
            start: "tg_start".into(),
            next: "tg_yield".into(),
            failed: "tg_cancelled".into(),
            assembled: "tg_cancelled".into(),
            depth: 0,
            sites: Vec::new(),
            budget: budgeted.then(|| "__coop_rem".into()),
            budget_used: false,
        });
    }

    /// Ends a coroutine whose body has returned. `lift_coroutine_frame` then moves what lives
    /// across a wait into the frame.
    pub(super) fn close_coroutine(
        mut self,
        name: &str,
    ) -> (MirFn, Vec<(String, String)>, regions::Tape) {
        let task = self.task.take().unwrap();
        self.regions.scopes.pop();
        self.regions.file_owners.pop();

        // Yield block: write pc to __frame[0] (spill stores inserted by lift_coroutine_frame) and return TG_PENDING
        self.start_block("tg_yield".into());
        self.put_word("__frame", 0, Local("__tg_pc".into()));
        self.terminate(MirTerminator::ReturnVal(C(TG_PENDING)));

        // Cancelled block: write pc = PC_CANCELLED and return TG_CANCELLED
        self.start_block("tg_cancelled".into());
        self.put_word("__frame", 0, C(PC_CANCELLED));
        self.terminate(MirTerminator::ReturnVal(C(TG_CANCELLED)));

        // Dispatch block: branch on __cancel < 0 to cancel_dispatch or resume_dispatch
        self.start_block("tg_dispatch".into());
        let cancel_disp = self.fresh_bb("tg_cancel_disp");
        let resume_disp = self.fresh_bb("tg_resume_disp");
        let is_cancel = self.compare(Local("__cancel".into()), MirCmp::Lt, C(0));
        self.branch(is_cancel, &cancel_disp, &resume_disp);

        self.start_block(resume_disp);
        for (i, (resume_bb, _)) in task.sites.iter().enumerate() {
            let matched = self.compare(Local("__tg_pc".into()), MirCmp::Eq, C(i as i64 + 1));
            let next = self.fresh_bb("tg_rnext");
            self.branch(matched, resume_bb, &next);
            self.start_block(next);
        }
        self.terminate(MirTerminator::Jump("tg_cancelled".into()));

        self.start_block(cancel_disp);
        for (i, (_, cancel_bb)) in task.sites.iter().enumerate() {
            let matched = self.compare(Local("__tg_pc".into()), MirCmp::Eq, C(i as i64 + 1));
            let next = self.fresh_bb("tg_cnext");
            self.branch(matched, cancel_bb, &next);
            self.start_block(next);
        }
        self.terminate(MirTerminator::Jump("tg_cancelled".into()));

        let mfn = MirFn {
            name: name.into(),
            export_name: name.into(),
            params: vec![
                MirParam {
                    name: "__frame".into(),
                    ty: MirType::PtrI64,
                    readonly: false,
                    noalias: NoAliasJustification::None,
                },
                MirParam {
                    name: "__cancel".into(),
                    ty: MirType::I64,
                    readonly: false,
                    noalias: NoAliasJustification::None,
                },
            ],
            ret_ty: MirType::I64,
            locals: self.locals,
            blocks: self.blocks,
            proven_verified: false,
            exported: false,
        };
        let tape = self.regions.finish(name, name, &mfn.params, None);
        (mfn, task.sites, tape)
    }
}

/// Lifts every `StackAllocWords`, `PoolInit`, and live-across-yield local inside a child
/// coroutine `MirFn` into static word offsets inside `__frame`, returning total frame words.
pub(super) fn lift_coroutine_frame(
    mfn: &mut MirFn,
    header_words: u64,
    sites: &[(String, String)],
) -> u64 {
    let mut next_word = header_words;

    // Pass 1: Lift all `StackAllocWords` and `PoolInit` into fixed offsets inside `__frame`.
    let mut stack_offs: BTreeMap<String, u64> = BTreeMap::new();
    let mut pool_offs: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut arena_tmps: Vec<String> = Vec::new();

    for blk in &mut mfn.blocks {
        let mut new_stmts = Vec::with_capacity(blk.stmts.len());
        for stmt in blk.stmts.drain(..) {
            match stmt {
                MirStmt::StackAllocWords { dst, words } => {
                    let off = *stack_offs.entry(dst.clone()).or_insert_with(|| {
                        let o = next_word;
                        next_word += words.max(1);
                        o
                    });
                    new_stmts.push(MirStmt::PtrOffset {
                        dst,
                        base: "__frame".into(),
                        bytes: C((off * 8) as i64),
                    });
                }
                MirStmt::PoolInit {
                    pool_dst,
                    buf_words,
                    cap_bytes,
                } => {
                    let (hdr_off, arena_off) =
                        *pool_offs.entry(pool_dst.clone()).or_insert_with(|| {
                            let h = next_word;
                            let a = h + 3;
                            next_word = a + buf_words.max(1);
                            (h, a)
                        });
                    let arena_tmp = format!("__tg_arena_{hdr_off}");
                    arena_tmps.push(arena_tmp.clone());
                    new_stmts.push(MirStmt::PtrOffset {
                        dst: pool_dst.clone(),
                        base: "__frame".into(),
                        bytes: C((hdr_off * 8) as i64),
                    });
                    new_stmts.push(MirStmt::PtrOffset {
                        dst: arena_tmp.clone(),
                        base: "__frame".into(),
                        bytes: C((arena_off * 8) as i64),
                    });
                    new_stmts.push(MirStmt::StorePtr {
                        base: pool_dst.clone(),
                        idx: C(0),
                        val: Local(arena_tmp),
                    });
                    new_stmts.push(MirStmt::StoreI64 {
                        base: pool_dst.clone(),
                        idx: C(1),
                        val: C(cap_bytes as i64),
                        bounds_proven: true,
                    });
                    new_stmts.push(MirStmt::StoreI64 {
                        base: pool_dst,
                        idx: C(2),
                        val: C(0),
                        bounds_proven: true,
                    });
                }
                other => new_stmts.push(other),
            }
        }
        blk.stmts = new_stmts;
    }
    for tmp in arena_tmps {
        mfn.locals.insert(tmp, MirType::PtrI64);
    }

    if sites.is_empty() {
        return next_word.max(1);
    }

    // Pass 2: Backward dataflow liveness to find locals live across suspension/cancellation sites.
    let n = mfn.blocks.len();
    let label_idx: BTreeMap<String, usize> = mfn
        .blocks
        .iter()
        .enumerate()
        .map(|(i, b)| (b.label.clone(), i))
        .collect();
    let mut uses: Vec<BTreeSet<String>> = vec![BTreeSet::new(); n];
    let mut defs: Vec<BTreeSet<String>> = vec![BTreeSet::new(); n];
    let mut succs: Vec<Vec<usize>> = vec![Vec::new(); n];

    for (i, blk) in mfn.blocks.iter().enumerate() {
        for stmt in &blk.stmts {
            stmt_uses_defs(stmt, &mut uses[i], &mut defs[i]);
        }
        term_uses_succs(&blk.term, &label_idx, &mut uses[i], &defs[i], &mut succs[i]);
    }

    let mut live_in: Vec<BTreeSet<String>> = vec![BTreeSet::new(); n];
    let mut live_out: Vec<BTreeSet<String>> = vec![BTreeSet::new(); n];
    let mut changed = true;
    while changed {
        changed = false;
        for i in (0..n).rev() {
            let mut out_set = BTreeSet::new();
            for &s in &succs[i] {
                out_set.extend(live_in[s].iter().cloned());
            }
            let mut in_set = uses[i].clone();
            for v in &out_set {
                if !defs[i].contains(v) {
                    in_set.insert(v.clone());
                }
            }
            if in_set != live_in[i] || out_set != live_out[i] {
                live_in[i] = in_set;
                live_out[i] = out_set;
                changed = true;
            }
        }
    }

    let mut spilled_set: BTreeSet<String> = BTreeSet::new();
    for (resume_bb, cancel_bb) in sites {
        if let Some(&ri) = label_idx.get(resume_bb) {
            spilled_set.extend(live_in[ri].iter().cloned());
        }
        if let Some(&ci) = label_idx.get(cancel_bb) {
            spilled_set.extend(live_in[ci].iter().cloned());
        }
    }
    spilled_set.remove("__frame");
    spilled_set.remove("__cancel");
    spilled_set.remove("__tg_pc");
    spilled_set.remove("__coop_rem");

    let mut spill_slots: Vec<(String, MirType, u64)> = Vec::new();
    for name in spilled_set {
        if let Some(&ty) = mfn.locals.get(&name) {
            let off = next_word;
            next_word += 1;
            spill_slots.push((name, ty, off));
        }
    }
    if spill_slots.is_empty() {
        return next_word.max(1);
    }

    // Pass 3: Populate `tg_init` (typed defaults), `tg_yield` (spills), and `tg_resume_reload` (reloads).
    let mut init_stmts = Vec::with_capacity(spill_slots.len());
    let mut spill_stmts = Vec::with_capacity(spill_slots.len() * 2);
    let mut reload_stmts = Vec::with_capacity(spill_slots.len() * 2);
    let mut extra_locals: Vec<(String, MirType)> = Vec::new();

    for (name, ty, off) in &spill_slots {
        let idx = C(*off as i64);
        match ty {
            MirType::I64 | MirType::Bool => {
                init_stmts.push(MirStmt::Assign {
                    dst: name.clone(),
                    val: C(0),
                });
                spill_stmts.push(MirStmt::StoreI64 {
                    base: "__frame".into(),
                    idx: idx.clone(),
                    val: Local(name.clone()),
                    bounds_proven: true,
                });
                reload_stmts.push(MirStmt::LoadI64 {
                    dst: name.clone(),
                    base: "__frame".into(),
                    idx,
                    bounds_proven: true,
                });
            }
            MirType::F64 => {
                init_stmts.push(MirStmt::Assign {
                    dst: name.clone(),
                    val: ConstF64(0),
                });
                spill_stmts.push(MirStmt::StoreF64 {
                    base: "__frame".into(),
                    idx: idx.clone(),
                    val: Local(name.clone()),
                    bounds_proven: true,
                });
                reload_stmts.push(MirStmt::LoadF64 {
                    dst: name.clone(),
                    base: "__frame".into(),
                    idx,
                    bounds_proven: true,
                });
            }
            MirType::F32 => {
                let bits_tmp = format!("__tg_f32_{off}");
                extra_locals.push((bits_tmp.clone(), MirType::I64));
                init_stmts.push(MirStmt::Assign {
                    dst: name.clone(),
                    val: ConstF32(0),
                });
                spill_stmts.push(MirStmt::BitcastF32ToI64 {
                    dst: bits_tmp.clone(),
                    val: Local(name.clone()),
                });
                spill_stmts.push(MirStmt::StoreI64 {
                    base: "__frame".into(),
                    idx: idx.clone(),
                    val: Local(bits_tmp.clone()),
                    bounds_proven: true,
                });
                reload_stmts.push(MirStmt::LoadI64 {
                    dst: bits_tmp.clone(),
                    base: "__frame".into(),
                    idx,
                    bounds_proven: true,
                });
                reload_stmts.push(MirStmt::BitcastI64ToF32 {
                    dst: name.clone(),
                    val: Local(bits_tmp),
                });
            }
            MirType::PtrI64 | MirType::PtrF64 | MirType::PoolPtr | MirType::SliceResPtr => {
                init_stmts.push(MirStmt::Assign {
                    dst: name.clone(),
                    val: Local("__frame".into()),
                });
                spill_stmts.push(MirStmt::StorePtr {
                    base: "__frame".into(),
                    idx: idx.clone(),
                    val: Local(name.clone()),
                });
                reload_stmts.push(MirStmt::LoadPtr {
                    dst: name.clone(),
                    base: "__frame".into(),
                    idx,
                });
            }
            MirType::Unit => {}
        }
    }
    for (n, t) in extra_locals {
        mfn.locals.insert(n, t);
    }

    for blk in &mut mfn.blocks {
        if blk.label == "tg_init" {
            blk.stmts = init_stmts.clone();
        } else if blk.label == "tg_yield" {
            blk.stmts.extend(spill_stmts.clone());
        } else if blk.label == "tg_resume_reload" {
            blk.stmts = reload_stmts.clone();
        }
    }

    next_word.max(1)
}

fn note_op_use(op: &MirOperand, uses: &mut BTreeSet<String>, defs: &BTreeSet<String>) {
    if let MirOperand::Local(n) = op
        && !defs.contains(n)
    {
        uses.insert(n.clone());
    }
}

fn note_name_use(n: &str, uses: &mut BTreeSet<String>, defs: &BTreeSet<String>) {
    if !defs.contains(n) {
        uses.insert(n.to_string());
    }
}

fn stmt_uses_defs(stmt: &MirStmt, uses: &mut BTreeSet<String>, defs: &mut BTreeSet<String>) {
    match stmt {
        MirStmt::ProvenAssume { lhs, rhs, .. } => {
            note_op_use(lhs, uses, defs);
            note_op_use(rhs, uses, defs);
        }
        MirStmt::Assign { dst, val }
        | MirStmt::BitUnOp { dst, val, .. }
        | MirStmt::IntToF32 { dst, val }
        | MirStmt::UIntToF32 { dst, val }
        | MirStmt::F32ToInt { dst, val }
        | MirStmt::F32ToUInt { dst, val }
        | MirStmt::IntToF64 { dst, val }
        | MirStmt::UIntToF64 { dst, val }
        | MirStmt::F64ToInt { dst, val }
        | MirStmt::F64ToUInt { dst, val }
        | MirStmt::F32ToF64 { dst, val }
        | MirStmt::F64ToF32 { dst, val }
        | MirStmt::BitcastF32ToI64 { dst, val }
        | MirStmt::BitcastI64ToF32 { dst, val }
        | MirStmt::BitcastF64ToI64 { dst, val }
        | MirStmt::BitcastI64ToF64 { dst, val } => {
            note_op_use(val, uses, defs);
            defs.insert(dst.clone());
        }
        MirStmt::BinOp { dst, lhs, rhs, .. }
        | MirStmt::F32BinOp { dst, lhs, rhs, .. }
        | MirStmt::FBinOp { dst, lhs, rhs, .. }
        | MirStmt::Cmp { dst, lhs, rhs, .. }
        | MirStmt::F32Cmp { dst, lhs, rhs, .. }
        | MirStmt::FCmp { dst, lhs, rhs, .. } => {
            note_op_use(lhs, uses, defs);
            note_op_use(rhs, uses, defs);
            defs.insert(dst.clone());
        }
        MirStmt::StackAllocWords { dst, .. } | MirStmt::ByteLiteral { dst, .. } => {
            defs.insert(dst.clone());
        }
        MirStmt::PoolInit { pool_dst, .. } => {
            defs.insert(pool_dst.clone());
        }
        MirStmt::LoadPtr { dst, base, idx }
        | MirStmt::LoadU8 { dst, base, idx }
        | MirStmt::LoadI64 { dst, base, idx, .. }
        | MirStmt::LoadF64 { dst, base, idx, .. } => {
            note_name_use(base, uses, defs);
            note_op_use(idx, uses, defs);
            defs.insert(dst.clone());
        }
        MirStmt::StorePtr { base, idx, val }
        | MirStmt::StoreU8 { base, idx, val }
        | MirStmt::StoreI64 { base, idx, val, .. }
        | MirStmt::StoreF64 { base, idx, val, .. } => {
            note_name_use(base, uses, defs);
            note_op_use(idx, uses, defs);
            note_op_use(val, uses, defs);
        }
        MirStmt::ThreadPair { dst, frames, .. } => {
            note_name_use(&frames[0], uses, defs);
            note_name_use(&frames[1], uses, defs);
            defs.insert(dst.clone());
        }
        MirStmt::ExecutorSubmit {
            dst,
            exec_id,
            slot_id,
            frame,
            ..
        } => {
            note_op_use(exec_id, uses, defs);
            note_op_use(slot_id, uses, defs);
            note_name_use(frame, uses, defs);
            defs.insert(dst.clone());
        }
        MirStmt::Call { dst, args, .. } => {
            for (op, _) in args {
                note_op_use(op, uses, defs);
            }
            if let Some(d) = dst {
                defs.insert(d.clone());
            }
        }
        MirStmt::PrintI64 { val } | MirStmt::PrintF64 { val } => {
            note_op_use(val, uses, defs);
        }
        MirStmt::PrintStr { .. } | MirStmt::Trap { .. } => {}
        MirStmt::PrintBytes { ptr, len } => {
            note_op_use(ptr, uses, defs);
            note_op_use(len, uses, defs);
        }
        MirStmt::LayoutOfI64 { dst, len } => {
            note_op_use(len, uses, defs);
            defs.insert(dst.clone());
        }
        MirStmt::PoolRemaining { dst, pool } => {
            note_name_use(pool, uses, defs);
            defs.insert(dst.clone());
        }
        MirStmt::PtrOffset { dst, base, bytes } => {
            note_name_use(base, uses, defs);
            note_op_use(bytes, uses, defs);
            defs.insert(dst.clone());
        }
        MirStmt::PtrNonNull { dst, ptr } => {
            note_op_use(ptr, uses, defs);
            defs.insert(dst.clone());
        }
        MirStmt::PoolAllocU8 {
            pool,
            len,
            dst_ok,
            dst_ptr,
            ..
        }
        | MirStmt::PoolAllocI64 {
            pool,
            len,
            dst_ok,
            dst_ptr,
            ..
        }
        | MirStmt::PoolAllocF64 {
            pool,
            len,
            dst_ok,
            dst_ptr,
            ..
        } => {
            note_name_use(pool, uses, defs);
            note_op_use(len, uses, defs);
            defs.insert(dst_ok.clone());
            defs.insert(dst_ptr.clone());
        }
        MirStmt::WriteSliceRes {
            out_res,
            ok,
            ptr,
            len,
        } => {
            note_name_use(out_res, uses, defs);
            note_op_use(ok, uses, defs);
            note_op_use(ptr, uses, defs);
            note_op_use(len, uses, defs);
        }
        MirStmt::CallSliceFn {
            xs_ptr,
            xs_len,
            pool,
            out_res,
            ..
        } => {
            note_name_use(xs_ptr, uses, defs);
            note_op_use(xs_len, uses, defs);
            note_name_use(pool, uses, defs);
            note_name_use(out_res, uses, defs);
        }
    }
}

fn term_uses_succs(
    term: &MirTerminator,
    label_idx: &BTreeMap<String, usize>,
    uses: &mut BTreeSet<String>,
    defs: &BTreeSet<String>,
    succs: &mut Vec<usize>,
) {
    match term {
        MirTerminator::Jump(t) => {
            if let Some(&i) = label_idx.get(t) {
                succs.push(i);
            }
        }
        MirTerminator::BranchCmp {
            lhs,
            rhs,
            then_bb,
            else_bb,
            ..
        } => {
            note_op_use(lhs, uses, defs);
            note_op_use(rhs, uses, defs);
            if let Some(&i) = label_idx.get(then_bb) {
                succs.push(i);
            }
            if let Some(&i) = label_idx.get(else_bb) {
                succs.push(i);
            }
        }
        MirTerminator::Return => {}
        MirTerminator::ReturnVal(op) => note_op_use(op, uses, defs),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interp::run_mir_main;
    use crate::lower_to_mir;
    use trout_syntax::parse_source;

    #[test]
    fn mir_interpreter_exercises_all_task_group_methods_and_frame_lifting() {
        let src = r#"
use std::task

struct PairCtx {
    scale: f64,
    bump: f32,
}

fn rich_worker(ctx: PairCtx, x: i64) -> Result[i64, i64] ! Async {
    pool local_p = StackPool::fixed(512)
    let mut scratch = match Bytes::try_alloc(mut local_p, 8, 0) {
        Ok(b) => b,
        Err(_) => return Err(99),
    }
    if x < 0 {
        return Err(-x)
    }
    let a: f64 = (x as f64) * ctx.scale
    let b: f32 = (x as f32) + ctx.bump
    let flag: bool = x > 0
    let bits: i64 = (x & 7) | (x << 1)
    if flag && scratch.len == 8 {
        Ok((a as i64) + (b as i64) + bits)
    } else {
        Err(1)
    }
}

fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(4)
    pool frames = StackPool::fixed(65536)
    let ctx = PairCtx { scale: 2.0, bump: 1.0 }
    let ok_sum: i64 = async scope(mut tasks) |s| {
        let mut g = match s.group_with(mut frames, 2, ctx, rich_worker) {
            Ok(gr) => gr,
            Err(_) => return -1,
        }
        let cap = g.capacity()
        let live0 = g.live()
        let comp0 = g.completed()
        if cap != 2 || live0 != 0 || comp0 != 0 || g.is_closed() || g.is_failed() {
            let _ = g.drain().await
            return -2
        }
        // Empty try_next returns Ok(None)
        match g.try_next() {
            Ok(None) => {},
            _ => {
                let _ = g.drain().await
                return -3
            },
        }
        let p = match g.reserve().await {
            Ok(p) => p,
            Err(_) => {
                let _ = g.drain().await
                return -4
            },
        }
        let _ = g.spawn_reserved(move p, 3)
        let _ = g.spawn(4).await
        if g.live() != 1 || g.completed() != 1 {
            let _ = g.drain().await
            return -5
        }
        let mut total: i64 = 0
        match g.try_next() {
            Ok(Some(v)) => { total += v },
            _ => {
                let _ = g.drain().await
                return -6
            },
        }
        if g.completed() != 1 {
            let _ = g.drain().await
            return -8
        }
        match g.next().await {
            Ok(Some(v)) => { total += v },
            _ => {
                let _ = g.drain().await
                return -7
            },
        }
        let _ = g.drain().await
        total
    }

    // Exercise try_next returning Err(NextFailed(e))
    let err_seen: i64 = async scope(mut tasks) |s| {
        let mut g = match s.group_with(mut frames, 2, ctx, rich_worker) {
            Ok(gr) => gr,
            Err(_) => return -10,
        }
        let _ = g.try_spawn(-17)
        let got = match g.try_next() {
            Err(task::NextFailed(e)) => e,
            _ => -11,
        }
        let _ = g.drain().await
        got
    }

    // x=3: (6 + 4 + (3 | 6)=7) = 17; x=4: (8 + 5 + (4 | 8)=12) = 25 -> sum=42; err_seen=17 -> 59
    ok_sum + err_seen
}
"#;
        let ast = parse_source(src).expect("parse");
        let mir = lower_to_mir("tg_unit", &[ast], &BTreeMap::new()).expect("lower");
        let out = run_mir_main(&mir, 2_000_000).expect("interp");
        assert_eq!(out.ret_i64, 59);
    }

    #[test]
    fn mir_interpreter_lifts_f32_f64_bool_pool_across_yield() {
        let src = r#"
use std::clock
use std::task

struct MixCtx {
    scale: f64,
    bump: f32,
}

fn yielding_worker(ctx: MixCtx, x: i64) -> Result[i64, i64] ! Async, Clock {
    pool local_p = StackPool::fixed(512)
    let mut scratch = match Bytes::try_alloc(mut local_p, 8, 0) {
        Ok(b) => b,
        Err(_) => return Err(99),
    }
    let a: f64 = (x as f64) * ctx.scale
    let b: f32 = (x as f32) + ctx.bump
    let flag: bool = x > 0
    clock::sleep_ns(1).await
    if flag && scratch.len == 8 {
        Ok((a as i64) + (b as i64))
    } else {
        Err(1)
    }
}

fn main() -> i64 ! Async, Clock {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(65536)
    let ctx = MixCtx { scale: 2.0, bump: 1.0 }
    async scope(mut tasks) |s| {
        let mut g = match s.group_with(mut frames, 2, ctx, yielding_worker) {
            Ok(gr) => gr,
            Err(_) => return -1,
        }
        let _ = g.try_spawn(3)
        let _ = g.try_spawn(5)
        let mut total: i64 = 0
        let mut done: bool = false
        while !done {
            match g.next().await {
                Ok(Some(v)) => { total += v },
                Ok(None) => { done = true },
                Err(_) => return -2,
            }
        }
        let _ = g.drain().await
        total
    }
}
"#;
        let ast = parse_source(src).expect("parse");
        let mir = lower_to_mir("tg_yield_unit", &[ast], &BTreeMap::new()).expect("lower");
        let out = run_mir_main(&mir, 2_000_000).expect("interp");
        // x=3: 6 + 4 = 10; x=5: 10 + 6 = 16 -> 26
        assert_eq!(out.ret_i64, 26);
    }

    #[test]
    fn stmt_uses_defs_tracks_operands_across_mir_variants() {
        let mut uses = BTreeSet::new();
        let mut defs = BTreeSet::new();
        let stmts = vec![
            MirStmt::Assign {
                dst: "a".into(),
                val: Local("x".into()),
            },
            MirStmt::BinOp {
                dst: "b".into(),
                op: MirBinOp::Add,
                lhs: Local("a".into()),
                rhs: Local("y".into()),
                nsw: false,
            },
            MirStmt::BitUnOp {
                dst: "bu".into(),
                op: MirBitUnOp::Clz,
                val: Local("a".into()),
            },
            MirStmt::F32BinOp {
                dst: "f1".into(),
                op: MirBinOp::Add,
                lhs: Local("fa".into()),
                rhs: Local("fb".into()),
            },
            MirStmt::FBinOp {
                dst: "d1".into(),
                op: MirBinOp::Add,
                lhs: Local("da".into()),
                rhs: Local("db".into()),
            },
            MirStmt::Cmp {
                dst: "c1".into(),
                lhs: Local("a".into()),
                cmp: MirCmp::Eq,
                rhs: Local("b".into()),
            },
            MirStmt::F32Cmp {
                dst: "c2".into(),
                lhs: Local("f1".into()),
                cmp: MirCmp::Lt,
                rhs: Local("fa".into()),
            },
            MirStmt::FCmp {
                dst: "c3".into(),
                lhs: Local("d1".into()),
                cmp: MirCmp::Gt,
                rhs: Local("da".into()),
            },
            MirStmt::IntToF32 {
                dst: "cf1".into(),
                val: Local("a".into()),
            },
            MirStmt::IntToF64 {
                dst: "cd1".into(),
                val: Local("a".into()),
            },
            MirStmt::F32ToInt {
                dst: "ci1".into(),
                val: Local("cf1".into()),
            },
            MirStmt::F64ToInt {
                dst: "ci2".into(),
                val: Local("cd1".into()),
            },
            MirStmt::F32ToF64 {
                dst: "cd2".into(),
                val: Local("cf1".into()),
            },
            MirStmt::F64ToF32 {
                dst: "cf2".into(),
                val: Local("cd2".into()),
            },
            MirStmt::BitcastF32ToI64 {
                dst: "bc1".into(),
                val: Local("cf2".into()),
            },
            MirStmt::BitcastI64ToF32 {
                dst: "bc2".into(),
                val: Local("bc1".into()),
            },
            MirStmt::BitcastF64ToI64 {
                dst: "bc3".into(),
                val: Local("cd2".into()),
            },
            MirStmt::BitcastI64ToF64 {
                dst: "bc4".into(),
                val: Local("bc3".into()),
            },
            MirStmt::PtrNonNull {
                dst: "nn".into(),
                ptr: Local("p0".into()),
            },
            MirStmt::PtrOffset {
                dst: "p1".into(),
                base: "p0".into(),
                bytes: C(8),
            },
            MirStmt::LoadI64 {
                dst: "lv".into(),
                base: "p1".into(),
                idx: C(0),
                bounds_proven: false,
            },
            MirStmt::StoreI64 {
                base: "p1".into(),
                idx: C(0),
                val: Local("lv".into()),
                bounds_proven: false,
            },
            MirStmt::LoadU8 {
                dst: "lu".into(),
                base: "p1".into(),
                idx: C(0),
            },
            MirStmt::StoreU8 {
                base: "p1".into(),
                idx: C(0),
                val: Local("lu".into()),
            },
            MirStmt::PrintI64 {
                val: Local("lv".into()),
            },
            MirStmt::PrintBytes {
                ptr: Local("p1".into()),
                len: C(4),
            },
            MirStmt::PoolRemaining {
                dst: "rem".into(),
                pool: "pl".into(),
            },
            MirStmt::PoolAllocI64 {
                pool: "pl".into(),
                len: C(4),
                dst_ok: "pa_ok".into(),
                dst_ptr: "pa_ptr".into(),
                fallible: true,
            },
            MirStmt::LayoutOfI64 {
                dst: "lo".into(),
                len: Local("x".into()),
            },
            MirStmt::ExecutorSubmit {
                dst: "es".into(),
                exec_id: Local("x".into()),
                slot_id: Local("y".into()),
                worker_fn: "w".into(),
                frame: "p0".into(),
            },
        ];
        for s in &stmts {
            stmt_uses_defs(s, &mut uses, &mut defs);
        }
        assert!(uses.contains("x"));
        assert!(uses.contains("y"));
        assert!(uses.contains("p0"));
        assert!(uses.contains("pl"));
        assert!(defs.contains("a"));
        assert!(defs.contains("pa_ptr"));
        assert!(defs.contains("es"));
    }

    #[test]
    fn next_timeout_lowers_and_runs_completion_timeout_error_and_empty() {
        let src = r#"
use std::clock
use std::task

fn slow_or_fast(x: i64) -> Result[i64, i64] ! Async, Clock {
    if x < 0 {
        return Err(0 - x)
    }
    if x == 100 {
        clock::sleep_ns(50000000).await
        return Ok(100)
    }
    Ok(x * 2)
}

fn main() -> i64 ! Async, Clock {
    let mut tasks = TaskPool::fixed(4)
    pool frames = StackPool::fixed(16384)
    let r1 = async scope(mut tasks) |s| {
        let mut g = match s.group(mut frames, 4, slow_or_fast) {
            Ok(gr) => gr,
            Err(_) => return -1,
        }
        let _ = g.try_spawn(7)
        let _ = g.try_spawn(100)
        // Fast task completes immediately on next_timeout
        let first = match g.next_timeout(200).await {
            Ok(Some(v)) => v,
            _ => -10,
        }
        // Slow task sleeps 50ms, so 1ms timeout returns Ok(None) while live == 1
        let timed_none = match g.next_timeout(1).await {
            Ok(None) => 1,
            _ => -20,
        }
        let still_live = g.live()
        // Wait for slow task to finish
        let second = match g.next_timeout(500).await {
            Ok(Some(v)) => v,
            _ => -30,
        }
        let _ = g.close()
        // Closed and empty returns Ok(None) immediately
        let empty = match g.next_timeout(50).await {
            Ok(None) => 1,
            _ => -40,
        }
        let _ = g.drain().await
        first + timed_none * 1000 + still_live * 10000 + second + empty * 100000
    }
    // Error propagation path through next_timeout
    let r2 = async scope(mut tasks) |s| {
        let mut g = match s.group(mut frames, 2, slow_or_fast) {
            Ok(gr) => gr,
            Err(_) => return -2,
        }
        let _ = g.try_spawn(-9)
        let e = match g.next_timeout(100).await {
            Err(code) => code,
            _ => -50,
        }
        let _ = g.drain().await
        e
    }
    r1 + r2 * 1000000
}
"#;
        let main_ast = parse_source(src).expect("parse");
        let mir = lower_to_mir("tg_next_timeout", &[main_ast], &BTreeMap::new()).expect("lower");
        let out = run_mir_main(&mir, 1_000_000).expect("interp").ret_i64;
        assert_eq!(out, 9_111_114);
    }

    #[test]
    fn persistent_executor_group_on_runs_in_mir_interpreter() {
        let src = r#"
use std::task

struct Ctx {
    bias: i64,
}

fn work(ctx: Ctx, x: i64) -> Result[i64, i64] {
    if x < 0 {
        return Err(0 - x)
    }
    Ok(ctx.bias + x * 2)
}

fn main() -> i64 ! Async, Thread {
    pool ep = StackPool::fixed(4096)
    let cfg = task::ExecutorConfig { workers: 2, queue_capacity: 16 }
    let exec = match task::executor_start(mut ep, cfg) {
        Ok(e) => e,
        Err(_) => return -1,
    }
    if exec.workers() != 2 || exec.queue_capacity() != 16 || exec.active_workers() != 0 {
        let _ = exec.shutdown()
        return -2
    }
    let mut tasks = TaskPool::fixed(8)
    pool frames = StackPool::fixed(32768)
    let ctx = Ctx { bias: 10 }
    let sum = async scope(mut tasks) |s| {
        let mut g = match s.group_with_budget_on(mut frames, 4, 32768, exec, ctx, work) {
            Ok(gr) => gr,
            Err(_) => return -3,
        }
        let _ = g.try_spawn(1)
        let _ = g.spawn(2).await
        let _ = g.try_spawn(3)
        let mut acc: i64 = 0
        let _ = g.close()
        while true {
            match g.next().await {
                Ok(Some(v)) => { acc = acc + v },
                Ok(None) => break,
                Err(_) => return -4,
            }
        }
        acc
    }
    let err_code = async scope(mut tasks) |s| {
        let mut g = match s.group_with_on(mut frames, 2, exec, ctx, work) {
            Ok(gr) => gr,
            Err(_) => return -5,
        }
        let _ = g.try_spawn(-7)
        match g.next().await {
            Err(e) => e,
            _ => -6,
        }
    }
    let _ = exec.shutdown()
    sum * 100 + err_code
}
"#;
        let main_ast = parse_source(src).expect("parse");
        let linked: Vec<_> =
            trout_check::stdlib::link(vec![("main.tr".into(), src.into(), main_ast)])
                .expect("link")
                .into_iter()
                .map(|(_, _, f)| f)
                .collect();
        let mir = lower_to_mir("tg_exec_interp", &linked, &BTreeMap::new()).expect("lower");
        let out = run_mir_main(&mir, 1_000_000).expect("interp").ret_i64;
        // (12 + 14 + 16) * 100 + 7 = 4207
        assert_eq!(out, 4207);
    }
}
