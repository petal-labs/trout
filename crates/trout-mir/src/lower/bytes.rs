use super::*;

impl FnLowerer<'_> {
    pub(super) fn materialize_str_const(&mut self, text: &str) -> Result<LoweredVal, LowerError> {
        let data_ptr = self.fresh_local("str_data", MirType::PtrI64);
        self.emit(MirStmt::ByteLiteral {
            dst: data_ptr.clone(),
            text: text.into(),
        });
        let hdr = self.alloc_aggregate("str_hdr", &ResolvedTy::Str)?;
        self.emit(MirStmt::StorePtr {
            base: hdr.clone(),
            idx: MirOperand::ConstI64(0),
            val: MirOperand::Local(data_ptr),
        });
        self.emit(MirStmt::StoreI64 {
            base: hdr.clone(),
            idx: MirOperand::ConstI64(1),
            val: MirOperand::ConstI64(text.len() as i64),
            bounds_proven: true,
        });
        Ok(LoweredVal::AggregatePtr {
            ptr_local: hdr,
            ty: ResolvedTy::Str,
        })
    }

    pub(super) fn ensure_bytes_parts(
        &mut self,
        val: LoweredVal,
    ) -> Result<(String, String), LowerError> {
        let bytes_val = match val {
            LoweredVal::StrConst(text) => self.materialize_str_const(&text)?,
            other => other,
        };
        let LoweredVal::AggregatePtr {
            ptr_local,
            ty: ResolvedTy::Str | ResolvedTy::Bytes,
        } = bytes_val
        else {
            return Err(err("expected `Str` or `Bytes` value"));
        };
        let data_ptr = self.fresh_local("b_ptr", MirType::PtrI64);
        let len_loc = self.fresh_local("b_len", MirType::I64);
        self.emit(MirStmt::LoadPtr {
            dst: data_ptr.clone(),
            base: ptr_local.clone(),
            idx: MirOperand::ConstI64(0),
        });
        self.emit(MirStmt::LoadI64 {
            dst: len_loc.clone(),
            base: ptr_local,
            idx: MirOperand::ConstI64(1),
            bounds_proven: true,
        });
        Ok((data_ptr, len_loc))
    }

    pub(super) fn lower_bytes_eq(
        &mut self,
        lv: LoweredVal,
        rv: LoweredVal,
    ) -> Result<LoweredVal, LowerError> {
        let (lp, ll) = self.ensure_bytes_parts(lv)?;
        let (rp, rl) = self.ensure_bytes_parts(rv)?;
        let res = self.fresh_local("beq_res", MirType::I64);
        let idx = self.fresh_local("beq_i", MirType::I64);

        let loop_init = self.fresh_bb("beq_init");
        let loop_hdr = self.fresh_bb("beq_hdr");
        let loop_body = self.fresh_bb("beq_body");
        let eq_bb = self.fresh_bb("beq_true");
        let ne_bb = self.fresh_bb("beq_false");
        let join_bb = self.fresh_bb("beq_join");

        self.terminate(MirTerminator::BranchCmp {
            lhs: MirOperand::Local(ll.clone()),
            cmp: MirCmp::Eq,
            rhs: MirOperand::Local(rl),
            then_bb: loop_init.clone(),
            else_bb: ne_bb.clone(),
        });

        self.start_block(loop_init);
        self.emit(MirStmt::Assign {
            dst: idx.clone(),
            val: MirOperand::ConstI64(0),
        });
        self.terminate(MirTerminator::Jump(loop_hdr.clone()));

        self.start_block(loop_hdr.clone());
        self.terminate(MirTerminator::BranchCmp {
            lhs: MirOperand::Local(idx.clone()),
            cmp: MirCmp::Lt,
            rhs: MirOperand::Local(ll),
            then_bb: loop_body.clone(),
            else_bb: eq_bb.clone(),
        });

        self.start_block(loop_body);
        let lb = self.fresh_local("beq_lb", MirType::I64);
        let rb = self.fresh_local("beq_rb", MirType::I64);
        self.emit(MirStmt::LoadU8 {
            dst: lb.clone(),
            base: lp,
            idx: MirOperand::Local(idx.clone()),
        });
        self.emit(MirStmt::LoadU8 {
            dst: rb.clone(),
            base: rp,
            idx: MirOperand::Local(idx.clone()),
        });
        let step_bb = self.fresh_bb("beq_step");
        self.terminate(MirTerminator::BranchCmp {
            lhs: MirOperand::Local(lb),
            cmp: MirCmp::Eq,
            rhs: MirOperand::Local(rb),
            then_bb: step_bb.clone(),
            else_bb: ne_bb.clone(),
        });

        self.start_block(step_bb);
        self.emit(MirStmt::BinOp {
            dst: idx.clone(),
            op: MirBinOp::Add,
            lhs: MirOperand::Local(idx),
            rhs: MirOperand::ConstI64(1),
            nsw: true,
        });
        self.terminate(MirTerminator::Jump(loop_hdr));

        self.start_block(eq_bb);
        self.emit(MirStmt::Assign {
            dst: res.clone(),
            val: MirOperand::ConstI64(1),
        });
        self.terminate(MirTerminator::Jump(join_bb.clone()));

        self.start_block(ne_bb);
        self.emit(MirStmt::Assign {
            dst: res.clone(),
            val: MirOperand::ConstI64(0),
        });
        self.terminate(MirTerminator::Jump(join_bb.clone()));

        self.start_block(join_bb);
        Ok(LoweredVal::Scalar {
            op: MirOperand::Local(res),
            ty: ResolvedTy::Int(IntKind::Bool),
        })
    }

    pub(super) fn extract_pool_arg(
        &mut self,
        arg: &CallArg,
        ctx_name: &str,
    ) -> Result<String, LowerError> {
        if let ExprKind::Ident(pvar) = &arg.expr.kind
            && let Some(pb) = self.vars.get(pvar).cloned()
            && matches!(pb.ty, ResolvedTy::StackPool | ResolvedTy::Chunk)
        {
            return Ok(self.pool_header(&pb));
        }
        Err(err(format!(
            "`{ctx_name}` first argument must be a `@stack` pool variable"
        )))
    }

    pub(super) fn result_bytes_ty(ty: ResolvedTy) -> ResolvedTy {
        ResolvedTy::Enum {
            name: "Result".into(),
            type_args: vec![
                ty,
                ResolvedTy::Enum {
                    name: "PoolFull".into(),
                    type_args: vec![],
                },
            ],
        }
    }

    pub(super) fn lower_bytes_try_alloc(
        &mut self,
        args: &[CallArg],
    ) -> Result<LoweredVal, LowerError> {
        if args.len() < 3 {
            return Err(err(
                "`Bytes::try_alloc(mut p, len, fill)` requires 3 arguments",
            ));
        }
        let pool_mir = self.extract_pool_arg(&args[0], "Bytes::try_alloc")?;
        let lv = self.lower_expr(&args[1].expr, Some(&ResolvedTy::Int(IntKind::I64)))?;
        let fv = self.lower_expr(&args[2].expr, Some(&ResolvedTy::Int(IntKind::U8)))?;
        let (LoweredVal::Scalar { op: len_op, .. }, LoweredVal::Scalar { op: fill_op, .. }) =
            (lv, fv)
        else {
            return Err(err("`Bytes::try_alloc` length and fill must be integers"));
        };
        let (ok, ptr, len) = self.alloc_filled_bytes(pool_mir, len_op, fill_op);
        self.view_result(
            Self::result_bytes_ty(ResolvedTy::Bytes),
            ok,
            ptr,
            len,
            MirOperand::ConstI64(0),
        )
    }

    pub(super) fn alloc_filled_bytes(
        &mut self,
        pool_mir: String,
        len_op: MirOperand,
        fill_op: MirOperand,
    ) -> (String, String, String) {
        let len_loc = self.fresh_local("ba_len", MirType::I64);
        self.emit(MirStmt::Assign {
            dst: len_loc.clone(),
            val: len_op,
        });
        let fill_loc = self.fresh_local("ba_fill", MirType::I64);
        self.emit(MirStmt::BinOp {
            dst: fill_loc.clone(),
            op: MirBinOp::BitAnd,
            lhs: fill_op,
            rhs: MirOperand::ConstI64(0xFF),
            nsw: false,
        });

        let ok_loc = self.fresh_local("ba_ok", MirType::I64);
        let ptr_loc = self.fresh_local("ba_ptr", MirType::PtrI64);
        let do_alloc = self.fresh_bb("ba_do");
        let bad_len = self.fresh_bb("ba_neg");
        let after_alloc = self.fresh_bb("ba_after");
        self.terminate(MirTerminator::BranchCmp {
            lhs: MirOperand::Local(len_loc.clone()),
            cmp: MirCmp::Ge,
            rhs: MirOperand::ConstI64(0),
            then_bb: do_alloc.clone(),
            else_bb: bad_len.clone(),
        });

        self.start_block(bad_len);
        self.emit(MirStmt::Assign {
            dst: ok_loc.clone(),
            val: MirOperand::ConstI64(0),
        });
        self.terminate(MirTerminator::Jump(after_alloc.clone()));

        self.start_block(do_alloc);
        self.emit(MirStmt::PoolAllocU8 {
            pool: pool_mir,
            len: MirOperand::Local(len_loc.clone()),
            dst_ok: ok_loc.clone(),
            dst_ptr: ptr_loc.clone(),
            fallible: true,
        });
        let fill_init = self.fresh_bb("ba_finit");
        let fill_hdr = self.fresh_bb("ba_fhdr");
        let fill_body = self.fresh_bb("ba_fbody");
        let idx = self.fresh_local("ba_i", MirType::I64);
        self.terminate(MirTerminator::BranchCmp {
            lhs: MirOperand::Local(ok_loc.clone()),
            cmp: MirCmp::Ne,
            rhs: MirOperand::ConstI64(0),
            then_bb: fill_init.clone(),
            else_bb: after_alloc.clone(),
        });

        self.start_block(fill_init);
        self.emit(MirStmt::Assign {
            dst: idx.clone(),
            val: MirOperand::ConstI64(0),
        });
        self.terminate(MirTerminator::Jump(fill_hdr.clone()));

        self.start_block(fill_hdr.clone());
        self.terminate(MirTerminator::BranchCmp {
            lhs: MirOperand::Local(idx.clone()),
            cmp: MirCmp::Lt,
            rhs: MirOperand::Local(len_loc.clone()),
            then_bb: fill_body.clone(),
            else_bb: after_alloc.clone(),
        });

        self.start_block(fill_body);
        self.emit(MirStmt::StoreU8 {
            base: ptr_loc.clone(),
            idx: MirOperand::Local(idx.clone()),
            val: MirOperand::Local(fill_loc),
        });
        self.emit(MirStmt::BinOp {
            dst: idx.clone(),
            op: MirBinOp::Add,
            lhs: MirOperand::Local(idx),
            rhs: MirOperand::ConstI64(1),
            nsw: true,
        });
        self.terminate(MirTerminator::Jump(fill_hdr));

        self.start_block(after_alloc);
        (ok_loc, ptr_loc, len_loc)
    }

    pub(super) fn copy_text(
        &mut self,
        args: &[CallArg],
        ty: ResolvedTy,
        check_utf8: bool,
    ) -> Result<LoweredVal, LowerError> {
        if args.len() < 2 {
            return Err(err("`Bytes::from_str(mut p, s)` requires 2 arguments"));
        }
        let pool_mir = self.extract_pool_arg(&args[0], "Bytes::from_str")?;
        let sv = self.lower_expr(&args[1].expr, None)?;
        if !check_utf8 && !matches!(sv.ty(), ResolvedTy::Str | ResolvedTy::StrLit) {
            return Err(err(
                "expected UTF-8 Str; use Str::from_bytes to validate Bytes",
            ));
        }
        let (sp, sl) = self.ensure_bytes_parts(sv)?;

        let ok_loc = self.fresh_local("bfs_ok", MirType::I64);
        let dst_ptr = self.fresh_local("bfs_ptr", MirType::PtrI64);
        let done = self.fresh_bb("copy_done");
        let error = self.fresh_local("utf8_error", MirType::I64);
        self.emit(MirStmt::Assign {
            dst: error.clone(),
            val: MirOperand::ConstI64(0),
        });
        if check_utf8 {
            let valid = self.runtime_call(
                "trout_rt_utf8",
                MirType::I64,
                vec![
                    (MirOperand::Local(sp.clone()), MirType::PtrI64),
                    (MirOperand::Local(sl.clone()), MirType::I64),
                ],
            );
            let alloc = self.fresh_bb("copy_alloc");
            self.emit(MirStmt::Assign {
                dst: ok_loc.clone(),
                val: MirOperand::ConstI64(0),
            });
            self.terminate(MirTerminator::BranchCmp {
                lhs: valid,
                cmp: MirCmp::Ne,
                rhs: MirOperand::ConstI64(0),
                then_bb: alloc.clone(),
                else_bb: done.clone(),
            });
            self.start_block(alloc);
            self.emit(MirStmt::Assign {
                dst: error.clone(),
                val: MirOperand::ConstI64(1),
            });
        }
        self.emit(MirStmt::PoolAllocU8 {
            pool: pool_mir,
            len: MirOperand::Local(sl.clone()),
            dst_ok: ok_loc.clone(),
            dst_ptr: dst_ptr.clone(),
            fallible: true,
        });

        let cp_init = self.fresh_bb("bfs_init");
        let cp_hdr = self.fresh_bb("bfs_hdr");
        let cp_body = self.fresh_bb("bfs_body");
        let cp_done = done;
        let idx = self.fresh_local("bfs_i", MirType::I64);
        self.terminate(MirTerminator::BranchCmp {
            lhs: MirOperand::Local(ok_loc.clone()),
            cmp: MirCmp::Ne,
            rhs: MirOperand::ConstI64(0),
            then_bb: cp_init.clone(),
            else_bb: cp_done.clone(),
        });

        self.start_block(cp_init);
        self.emit(MirStmt::Assign {
            dst: idx.clone(),
            val: MirOperand::ConstI64(0),
        });
        self.terminate(MirTerminator::Jump(cp_hdr.clone()));

        self.start_block(cp_hdr.clone());
        self.terminate(MirTerminator::BranchCmp {
            lhs: MirOperand::Local(idx.clone()),
            cmp: MirCmp::Lt,
            rhs: MirOperand::Local(sl.clone()),
            then_bb: cp_body.clone(),
            else_bb: cp_done.clone(),
        });

        self.start_block(cp_body);
        let ch = self.fresh_local("bfs_c", MirType::I64);
        self.emit(MirStmt::LoadU8 {
            dst: ch.clone(),
            base: sp,
            idx: MirOperand::Local(idx.clone()),
        });
        self.emit(MirStmt::StoreU8 {
            base: dst_ptr.clone(),
            idx: MirOperand::Local(idx.clone()),
            val: MirOperand::Local(ch),
        });
        self.emit(MirStmt::BinOp {
            dst: idx.clone(),
            op: MirBinOp::Add,
            lhs: MirOperand::Local(idx),
            rhs: MirOperand::ConstI64(1),
            nsw: true,
        });
        self.terminate(MirTerminator::Jump(cp_hdr));

        self.start_block(cp_done);
        let mut res_ty = Self::result_bytes_ty(ty);
        if check_utf8 && let ResolvedTy::Enum { type_args, .. } = &mut res_ty {
            type_args[1] = ResolvedTy::Enum {
                name: "Utf8Error".into(),
                type_args: vec![],
            };
        }
        self.view_result(res_ty, ok_loc, dst_ptr, sl, MirOperand::Local(error))
    }

    pub(super) fn view_result(
        &mut self,
        res_ty: ResolvedTy,
        ok_loc: String,
        dst_ptr: String,
        len: String,
        error: MirOperand,
    ) -> Result<LoweredVal, LowerError> {
        let res_ptr = self.alloc_aggregate("view_result", &res_ty)?;
        self.emit(MirStmt::StoreI64 {
            base: res_ptr.clone(),
            idx: MirOperand::ConstI64(0),
            val: MirOperand::Local(ok_loc.clone()),
            bounds_proven: true,
        });
        let success = self.fresh_bb("text_payload");
        let failure = self.fresh_bb("text_error");
        let end = self.fresh_bb("text_done");
        self.branch(MirOperand::Local(ok_loc), &success, &failure);
        self.start_block(failure);
        self.put_word(&res_ptr, 1, error);
        self.put_word(&res_ptr, 2, MirOperand::ConstI64(0));
        self.terminate(MirTerminator::Jump(end.clone()));
        self.start_block(success);
        self.emit(MirStmt::StorePtr {
            base: res_ptr.clone(),
            idx: MirOperand::ConstI64(1),
            val: MirOperand::Local(dst_ptr),
        });
        self.emit(MirStmt::StoreI64 {
            base: res_ptr.clone(),
            idx: MirOperand::ConstI64(2),
            val: MirOperand::Local(len),
            bounds_proven: true,
        });
        self.start_block(end);
        Ok(LoweredVal::AggregatePtr {
            ptr_local: res_ptr,
            ty: res_ty,
        })
    }

    pub(super) fn freeze_text(
        &mut self,
        args: &[CallArg],
        with_len: bool,
    ) -> Result<LoweredVal, LowerError> {
        let expected_args = if with_len { 2 } else { 1 };
        if args.len() != expected_args {
            return Err(err(if with_len {
                "`Bytes::into_str_prefix(move b, len)` requires 2 arguments"
            } else {
                "`Bytes::into_str(move b)` requires 1 argument"
            }));
        }
        if args[0].mode != ParamMode::Move {
            return Err(err(
                "`Bytes::into_str` requires moving its `Bytes` argument with `move`",
            ));
        }
        let bv = self.lower_expr(&args[0].expr, Some(&ResolvedTy::Bytes))?;
        if bv.ty() != ResolvedTy::Bytes {
            return Err(err("`Bytes::into_str` requires a `Bytes` value"));
        }
        let (ptr, cap_len) = self.ensure_bytes_parts(bv)?;

        let ok_loc = self.fresh_local("fs_ok", MirType::I64);
        self.emit(MirStmt::Assign {
            dst: ok_loc.clone(),
            val: MirOperand::ConstI64(0),
        });
        let target_len = if with_len {
            let req = self.int_expr(&args[1].expr)?;
            let len_loc = self.fresh_local("fs_len", MirType::I64);
            self.emit(MirStmt::Assign {
                dst: len_loc.clone(),
                val: req,
            });
            let check_hi = self.fresh_bb("fs_check_hi");
            let check_utf8 = self.fresh_bb("fs_check_utf8");
            let done = self.fresh_bb("fs_done");
            self.terminate(MirTerminator::BranchCmp {
                lhs: MirOperand::Local(len_loc.clone()),
                cmp: MirCmp::Ge,
                rhs: MirOperand::ConstI64(0),
                then_bb: check_hi.clone(),
                else_bb: done.clone(),
            });
            self.start_block(check_hi);
            self.terminate(MirTerminator::BranchCmp {
                lhs: MirOperand::Local(len_loc.clone()),
                cmp: MirCmp::Le,
                rhs: MirOperand::Local(cap_len),
                then_bb: check_utf8.clone(),
                else_bb: done.clone(),
            });
            self.start_block(check_utf8);
            let valid = self.runtime_call(
                "trout_rt_utf8",
                MirType::I64,
                vec![
                    (MirOperand::Local(ptr.clone()), MirType::PtrI64),
                    (MirOperand::Local(len_loc.clone()), MirType::I64),
                ],
            );
            let is_ok = self.compare(valid, MirCmp::Ne, MirOperand::ConstI64(0));
            self.emit(MirStmt::Assign {
                dst: ok_loc.clone(),
                val: is_ok,
            });
            self.terminate(MirTerminator::Jump(done.clone()));
            self.start_block(done);
            len_loc
        } else {
            let valid = self.runtime_call(
                "trout_rt_utf8",
                MirType::I64,
                vec![
                    (MirOperand::Local(ptr.clone()), MirType::PtrI64),
                    (MirOperand::Local(cap_len.clone()), MirType::I64),
                ],
            );
            let is_ok = self.compare(valid, MirCmp::Ne, MirOperand::ConstI64(0));
            self.emit(MirStmt::Assign {
                dst: ok_loc.clone(),
                val: is_ok,
            });
            cap_len
        };

        let res_ty = ResolvedTy::Enum {
            name: "Result".into(),
            type_args: vec![
                ResolvedTy::Str,
                ResolvedTy::Enum {
                    name: "Utf8Error".into(),
                    type_args: vec![],
                },
            ],
        };
        self.view_result(res_ty, ok_loc, ptr, target_len, MirOperand::ConstI64(0))
    }
}
