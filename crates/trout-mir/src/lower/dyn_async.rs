//! Async `dyn` calls that can reach themselves again.
//!
//! A task's frame normally holds the state of everything the task waits on. That works for an
//! async `dyn` call until an implementation makes the same `dyn` call: the chain of wrappers has
//! no largest size. The inner call then gets a coroutine of its own, one per implementation, and
//! its frame comes from the pool that the call passes:
//!
//! - word 0: where the coroutine waits
//! - word 1: what's left of the task's turn
//! - then the arguments, the result, and every local that lives across a wait
use super::*;
use MirOperand::{ConstI64 as C, Local};
use task_group::{PC_COMPLETE, TG_OK, TG_PENDING, lift_coroutine_frame};

const BUDGET: i64 = 1;
const ARGS: i64 = 2;
/// The word of a pool header that holds the bytes in use.
const POOL_USED: i64 = 2;

/// An inner call whose state is in a pool.
#[derive(Clone)]
pub(super) struct PoolFrame {
    poll: String,
    frame: String,
}

fn sizer(name: &str, words: u64) -> MirFn {
    MirFn {
        name: name.into(),
        export_name: name.into(),
        params: Vec::new(),
        ret_ty: MirType::I64,
        locals: BTreeMap::new(),
        blocks: vec![MirBlock {
            label: "entry".into(),
            stmts: Vec::new(),
            term: MirTerminator::ReturnVal(C(words as i64)),
        }],
        proven_verified: false,
        exported: false,
    }
}

impl FnLowerer<'_> {
    /// Runs `key` as a coroutine with its frame in `pool`, and waits for its result. `export` is
    /// the name of the same method compiled as an ordinary function.
    pub(super) fn call_in_pool_frame(
        &mut self,
        pool: &str,
        key: &str,
        export: &str,
        tmpl: FnTemplate,
        args: Vec<(MirOperand, MirType)>,
        ret: &ResolvedTy,
    ) -> Result<PooledResult, LowerError> {
        if self.index.owns_pool(ret) {
            return Err(err(format!(
                "`{}` returns a value that owns memory, so its state can't be kept in a pool",
                tmpl.decl.sig.name
            )));
        }
        let types: Vec<_> = args.iter().map(|(_, ty)| *ty).collect();
        let (poll, size) = self.pool_frame_coroutine(key, export, tmpl, &types, ret)?;

        let start = self.fresh_local("dyn_frame_start", MirType::I64);
        let used = self.word(pool, POOL_USED);
        self.emit(MirStmt::Assign {
            dst: start.clone(),
            val: used,
        });
        let words = self.fresh_local("dyn_frame_words", MirType::I64);
        self.emit(MirStmt::Call {
            dst: Some(words.clone()),
            callee: size.into(),
            args: Vec::new(),
        });
        let frame = self.fresh_local("dyn_frame", MirType::PtrI64);
        let ok = self.fresh_local("dyn_frame_ok", MirType::I64);
        self.emit(MirStmt::PoolAllocI64 {
            pool: pool.into(),
            len: Local(words),
            dst_ok: ok.clone(),
            dst_ptr: frame.clone(),
            fallible: false,
        });
        self.emit_trap_if_zero(Local(ok), 104);
        let end = self.fresh_local("dyn_frame_end", MirType::I64);
        let used = self.word(pool, POOL_USED);
        self.emit(MirStmt::Assign {
            dst: end.clone(),
            val: used,
        });
        self.put_word(&frame, 0, C(0));
        for (i, (arg, ty)) in args.into_iter().enumerate() {
            self.put_frame_arg(&frame, ARGS + i as i64, arg, ty);
        }
        self.wait_for_pool_frame(&PoolFrame {
            poll,
            frame: frame.clone(),
        });
        let value = self.load_val_from_words(&frame, ARGS as u64 + types.len() as u64, ret)?;
        Ok(PooledResult {
            value,
            pool: pool.into(),
            start,
            end,
        })
    }

    /// Gives the frame back to its pool, unless the call left something behind it.
    pub(super) fn release_pool_frame(&mut self, done: &PooledResult) {
        let release = self.fresh_bb("dyn_frame_release");
        let released = self.fresh_bb("dyn_frame_released");
        let used = self.word(&done.pool, POOL_USED);
        let last = self.compare(used, MirCmp::Eq, Local(done.end.clone()));
        self.branch(last, &release, &released);
        self.start_block(release);
        self.put_word(&done.pool, POOL_USED, Local(done.start.clone()));
        self.terminate(MirTerminator::Jump(released.clone()));
        self.start_block(released);
    }

    fn wait_for_pool_frame(&mut self, call: &PoolFrame) {
        if self.task.is_none() {
            self.wait_beside_group(call);
            return;
        }
        let resume = self.fresh_bb("resume_dyn");
        let cancel = self.fresh_bb("drop_dyn");
        let pending = self.fresh_bb("suspended_dyn");
        let ready = self.fresh_bb("ready_dyn");
        let task = self.task.as_mut().unwrap();
        task.sites.push((resume.clone(), cancel.clone()));
        task.budget_used |= task.budget.is_some();
        let (site, pc, next, depth, assembled, budget) = (
            task.sites.len() as i64,
            task.pc.clone(),
            task.next.clone(),
            task.depth,
            task.assembled.clone(),
            task.budget.clone(),
        );
        self.terminate(MirTerminator::Jump(resume.clone()));

        self.start_block(resume);
        self.put_word(&call.frame, BUDGET, budget.clone().map_or(C(0), Local));
        let status = self.poll_pool_frame(call, 0);
        let suspended = self.compare(status, MirCmp::Eq, C(TG_PENDING));
        self.branch(suspended, &pending, &ready);

        self.start_block(pending);
        self.emit(MirStmt::Assign {
            dst: pc,
            val: C(site),
        });
        self.terminate(MirTerminator::Jump(next));

        self.start_block(cancel);
        self.poll_pool_frame(call, -1);
        self.drop_scopes_from(depth);
        self.terminate(MirTerminator::Jump(assembled));

        self.start_block(ready);
        if let Some(budget) = budget {
            let left = self.word(&call.frame, BUDGET);
            self.emit(MirStmt::Assign {
                dst: budget,
                val: left,
            });
        }
    }

    /// Waits in the body of a task group's scope, where the group's tasks run in the meantime.
    fn wait_beside_group(&mut self, call: &PoolFrame) {
        self.put_word(&call.frame, BUDGET, C(0));
        if let Some(group) = &mut self.group_scope {
            group.waiting = Some(call.clone());
        }
        self.pump_group_until_ready(TG_PENDING, |this| this.poll_pool_frame(call, 0));
        if let Some(group) = &mut self.group_scope {
            group.waiting = None;
        }
    }

    pub(super) fn poll_pool_frame(&mut self, call: &PoolFrame, cancel: i64) -> MirOperand {
        let status = self.fresh_local("dyn_status", MirType::I64);
        self.emit(MirStmt::Call {
            dst: Some(status.clone()),
            callee: call.poll.clone().into(),
            args: vec![
                (Local(call.frame.clone()), MirType::PtrI64),
                (C(cancel), MirType::I64),
            ],
        });
        Local(status)
    }

    fn put_frame_arg(&mut self, frame: &str, at: i64, val: MirOperand, ty: MirType) {
        let base = frame.to_string();
        let idx = C(at);
        match ty {
            MirType::F64 => self.emit(MirStmt::StoreF64 {
                base,
                idx,
                val,
                bounds_proven: true,
            }),
            MirType::F32 => {
                let bits = self.fresh_local("dyn_arg_bits", MirType::I64);
                self.emit(MirStmt::BitcastF32ToI64 {
                    dst: bits.clone(),
                    val,
                });
                self.put_word(frame, at, Local(bits));
            }
            MirType::PtrI64 | MirType::PtrF64 | MirType::PoolPtr | MirType::SliceResPtr => {
                self.emit(MirStmt::StorePtr { base, idx, val });
            }
            MirType::I64 | MirType::Bool | MirType::Unit => self.put_word(frame, at, val),
        }
    }

    fn frame_arg(&mut self, at: i64, ty: MirType) -> (MirOperand, MirType) {
        let base = "__frame".to_string();
        let idx = C(at);
        let dst = self.fresh_local("dyn_arg", ty);
        match ty {
            MirType::F64 => self.emit(MirStmt::LoadF64 {
                dst: dst.clone(),
                base,
                idx,
                bounds_proven: true,
            }),
            MirType::F32 => {
                let bits = self.word("__frame", at);
                self.emit(MirStmt::BitcastI64ToF32 {
                    dst: dst.clone(),
                    val: bits,
                });
            }
            MirType::PtrI64 | MirType::PtrF64 | MirType::PoolPtr | MirType::SliceResPtr => {
                self.emit(MirStmt::LoadPtr {
                    dst: dst.clone(),
                    base,
                    idx,
                });
            }
            MirType::I64 | MirType::Bool | MirType::Unit => self.emit(MirStmt::LoadI64 {
                dst: dst.clone(),
                base,
                idx,
                bounds_proven: true,
            }),
        }
        (Local(dst), ty)
    }

    /// The coroutine for `key`, and a function that returns the size of its frame in words. The
    /// coroutine can wait on itself, so its size is known only once it is lowered.
    fn pool_frame_coroutine(
        &mut self,
        key: &str,
        export: &str,
        tmpl: FnTemplate,
        args: &[MirType],
        ret: &ResolvedTy,
    ) -> Result<(String, String), LowerError> {
        let poll = format!("__trout_dyn_poll_{export}");
        let size = format!("__trout_dyn_words_{export}");
        if self.index.helper_fns.contains_key(&size) {
            return Ok((poll, size));
        }
        self.index.helper_fns.insert(size.clone(), sizer(&size, 0));

        let mut body = FnLowerer::coroutine(self.index, &poll, BTreeMap::new());
        let budget = body.word("__frame", BUDGET);
        body.open_coroutine(Some(budget));
        let params = args
            .iter()
            .enumerate()
            .map(|(i, ty)| body.frame_arg(ARGS + i as i64, *ty))
            .collect();
        let value = body.inline_template(
            key,
            tmpl,
            BTreeMap::new(),
            params,
            BTreeMap::new(),
            ret.clone(),
        )?;
        let out = ARGS as u64 + args.len() as u64;
        if *ret != ResolvedTy::Unit {
            body.store_val_into_words(&value, "__frame", out)?;
        }
        body.put_word("__frame", BUDGET, Local("__coop_rem".into()));
        body.put_word("__frame", 0, C(PC_COMPLETE));
        body.terminate(MirTerminator::ReturnVal(C(TG_OK)));

        let header = out + body.index.word_count(ret)?;
        let (mut poll_fn, sites, _) = body.close_coroutine(&poll);
        let words = lift_coroutine_frame(&mut poll_fn, header, &sites);
        self.index.helper_fns.insert(poll.clone(), poll_fn);
        self.index
            .helper_fns
            .insert(size.clone(), sizer(&size, words));
        Ok((poll, size))
    }
}

/// The result of an inner call, still in the call's frame.
pub(super) struct PooledResult {
    pub value: LoweredVal,
    pool: String,
    start: String,
    end: String,
}
