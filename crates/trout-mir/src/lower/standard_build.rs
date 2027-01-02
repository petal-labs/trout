//! Construct immutable text without exposing a writable alias to its new storage.
use super::*;
use MirOperand::{ConstI64 as C, Local};
impl FnLowerer<'_> {
    pub(super) fn build_text(
        &mut self,
        p: &CallArg,
        n: &CallArg,
        f: &CallArg,
    ) -> Result<LoweredVal, LowerError> {
        let pool = self.extract_pool_arg(p, "core::build_text")?;
        let len = self.int_expr(&n.expr)?;
        let ExprKind::Closure { params, body, .. } = &f.expr.kind else {
            return Err(err("text initializer must be a byte expression"));
        };
        let [param] = params.as_slice() else {
            return Err(err("text initializer expects one index"));
        };
        if !pure_byte(body) {
            return Err(err(
                "text initializer must use only arithmetic and checked byte reads",
            ));
        }
        let idx = self.fresh_local("text_index", MirType::I64);
        let ptr = self.fresh_local("text_data", MirType::PtrI64);
        let ok = self.fresh_local("text_ok", MirType::I64);
        let before = self.word(&pool, 2);
        self.emit(MirStmt::PoolAllocU8 {
            pool: pool.clone(),
            len: len.clone(),
            dst_ok: ok.clone(),
            dst_ptr: ptr.clone(),
            fallible: true,
        });
        let init = self.fresh_bb("initialize_text");
        let next = self.fresh_bb("next_byte");
        let write = self.fresh_bb("write_byte");
        let check = self.fresh_bb("validate_text");
        let bad = self.fresh_bb("invalid_text");
        let done = self.fresh_bb("text_ready");
        self.branch(Local(ok.clone()), &init, &done);
        self.start_block(init);
        self.emit(MirStmt::Assign {
            dst: idx.clone(),
            val: C(0),
        });
        self.start_block(next.clone());
        let more = self.compare(Local(idx.clone()), MirCmp::Lt, len.clone());
        self.branch(more, &write, &check);
        self.start_block(write);
        let old = self.vars.insert(
            param.clone(),
            VarBinding {
                mir_name: idx.clone(),
                ty: ResolvedTy::Int(IntKind::I64),
                is_ptr_to_scalar: false,
            },
        );
        let byte = self.int_expr(body)?;
        self.vars.remove(param);
        if let Some(v) = old {
            self.vars.insert(param.clone(), v);
        }
        self.emit(MirStmt::StoreU8 {
            base: ptr.clone(),
            idx: Local(idx.clone()),
            val: byte,
        });
        let add = self.math(MirBinOp::Add, Local(idx.clone()), C(1));
        self.emit(MirStmt::Assign { dst: idx, val: add });
        self.terminate(MirTerminator::Jump(next));
        self.start_block(check);
        let valid = self.runtime_call(
            "trout_rt_utf8",
            MirType::I64,
            vec![
                (Local(ptr.clone()), MirType::PtrI64),
                (len.clone(), MirType::I64),
            ],
        );
        self.branch(valid, &done, &bad);
        self.start_block(bad);
        self.put_word(&pool, 2, before);
        self.emit(MirStmt::Assign {
            dst: ok.clone(),
            val: C(0),
        });
        self.start_block(done);
        let n = self.fresh_local("text_len", MirType::I64);
        self.emit(MirStmt::Assign {
            dst: n.clone(),
            val: len,
        });
        self.view_result(Self::result_bytes_ty(ResolvedTy::Str), ok, ptr, n, C(0))
    }
}
fn pure_byte(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Ident(_) | ExprKind::IntLit(_) | ExprKind::BoolLit(_) => true,
        ExprKind::Field { target, .. }
        | ExprKind::Grouped(target)
        | ExprKind::Unary { expr: target, .. }
        | ExprKind::Cast { expr: target, .. } => pure_byte(target),
        ExprKind::Binary { lhs, rhs, .. } => pure_byte(lhs) && pure_byte(rhs),
        ExprKind::If {
            cond,
            then_branch,
            else_branch,
        } => {
            pure_byte(cond)
                && then_branch.stmts.is_empty()
                && then_branch.tail.as_deref().is_some_and(pure_byte)
                && else_branch.as_deref().is_some_and(pure_byte)
        }
        ExprKind::Block(b) => b.stmts.is_empty() && b.tail.as_deref().is_some_and(pure_byte),
        ExprKind::Call { callee, args } => {
            matches!(&callee.kind,ExprKind::Path(p) if p.display_str()=="core::octet")
                && args
                    .iter()
                    .all(|a| a.mode == ParamMode::In && pure_byte(&a.expr))
        }
        _ => false,
    }
}
