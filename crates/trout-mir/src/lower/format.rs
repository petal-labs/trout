use super::*;

impl FnLowerer<'_> {
    pub(super) fn lower_fmt_concat(&mut self, args: &[CallArg]) -> Result<LoweredVal, LowerError> {
        if args.len() < 3 {
            return Err(err("`fmt::concat(mut p, a, b)` requires 3 arguments"));
        }
        let pool_mir = self.extract_pool_arg(&args[0], "fmt::concat")?;
        let av = self.lower_expr(&args[1].expr, None)?;
        if !matches!(av.ty(), ResolvedTy::Str | ResolvedTy::StrLit) {
            return Err(err("formatting requires Str"));
        }
        let bv = self.lower_expr(&args[2].expr, None)?;
        if !matches!(bv.ty(), ResolvedTy::Str | ResolvedTy::StrLit) {
            return Err(err("formatting requires Str"));
        }
        let (ap, al) = self.ensure_bytes_parts(av)?;
        let (bp, bl) = self.ensure_bytes_parts(bv)?;

        let total = self.fresh_local("cat_tot", MirType::I64);
        self.emit(MirStmt::BinOp {
            dst: total.clone(),
            op: MirBinOp::Add,
            lhs: MirOperand::Local(al.clone()),
            rhs: MirOperand::Local(bl.clone()),
            nsw: false,
        });

        let ok_loc = self.fresh_local("cat_ok", MirType::I64);
        let dst_ptr = self.fresh_local("cat_ptr", MirType::PtrI64);
        self.emit(MirStmt::PoolAllocU8 {
            pool: pool_mir,
            len: MirOperand::Local(total.clone()),
            dst_ok: ok_loc.clone(),
            dst_ptr: dst_ptr.clone(),
            fallible: true,
        });

        let copy_a_init = self.fresh_bb("cat_a_init");
        let copy_a_hdr = self.fresh_bb("cat_a_hdr");
        let copy_a_body = self.fresh_bb("cat_a_body");
        let copy_b_init = self.fresh_bb("cat_b_init");
        let copy_b_hdr = self.fresh_bb("cat_b_hdr");
        let copy_b_body = self.fresh_bb("cat_b_body");
        let done_bb = self.fresh_bb("cat_done");
        let i_loc = self.fresh_local("cat_i", MirType::I64);

        self.terminate(MirTerminator::BranchCmp {
            lhs: MirOperand::Local(ok_loc.clone()),
            cmp: MirCmp::Ne,
            rhs: MirOperand::ConstI64(0),
            then_bb: copy_a_init.clone(),
            else_bb: done_bb.clone(),
        });

        self.start_block(copy_a_init);
        self.emit(MirStmt::Assign {
            dst: i_loc.clone(),
            val: MirOperand::ConstI64(0),
        });
        self.terminate(MirTerminator::Jump(copy_a_hdr.clone()));

        self.start_block(copy_a_hdr.clone());
        self.terminate(MirTerminator::BranchCmp {
            lhs: MirOperand::Local(i_loc.clone()),
            cmp: MirCmp::Lt,
            rhs: MirOperand::Local(al.clone()),
            then_bb: copy_a_body.clone(),
            else_bb: copy_b_init.clone(),
        });

        self.start_block(copy_a_body);
        let ca = self.fresh_local("cat_ca", MirType::I64);
        self.emit(MirStmt::LoadU8 {
            dst: ca.clone(),
            base: ap,
            idx: MirOperand::Local(i_loc.clone()),
        });
        self.emit(MirStmt::StoreU8 {
            base: dst_ptr.clone(),
            idx: MirOperand::Local(i_loc.clone()),
            val: MirOperand::Local(ca),
        });
        self.emit(MirStmt::BinOp {
            dst: i_loc.clone(),
            op: MirBinOp::Add,
            lhs: MirOperand::Local(i_loc.clone()),
            rhs: MirOperand::ConstI64(1),
            nsw: true,
        });
        self.terminate(MirTerminator::Jump(copy_a_hdr));

        self.start_block(copy_b_init);
        self.emit(MirStmt::Assign {
            dst: i_loc.clone(),
            val: MirOperand::ConstI64(0),
        });
        self.terminate(MirTerminator::Jump(copy_b_hdr.clone()));

        self.start_block(copy_b_hdr.clone());
        self.terminate(MirTerminator::BranchCmp {
            lhs: MirOperand::Local(i_loc.clone()),
            cmp: MirCmp::Lt,
            rhs: MirOperand::Local(bl),
            then_bb: copy_b_body.clone(),
            else_bb: done_bb.clone(),
        });

        self.start_block(copy_b_body);
        let cb = self.fresh_local("cat_cb", MirType::I64);
        let d_idx = self.fresh_local("cat_di", MirType::I64);
        self.emit(MirStmt::LoadU8 {
            dst: cb.clone(),
            base: bp,
            idx: MirOperand::Local(i_loc.clone()),
        });
        self.emit(MirStmt::BinOp {
            dst: d_idx.clone(),
            op: MirBinOp::Add,
            lhs: MirOperand::Local(al),
            rhs: MirOperand::Local(i_loc.clone()),
            nsw: false,
        });
        self.emit(MirStmt::StoreU8 {
            base: dst_ptr.clone(),
            idx: MirOperand::Local(d_idx),
            val: MirOperand::Local(cb),
        });
        self.emit(MirStmt::BinOp {
            dst: i_loc.clone(),
            op: MirBinOp::Add,
            lhs: MirOperand::Local(i_loc),
            rhs: MirOperand::ConstI64(1),
            nsw: true,
        });
        self.terminate(MirTerminator::Jump(copy_b_hdr));

        self.start_block(done_bb);
        self.view_result(
            Self::result_bytes_ty(ResolvedTy::Str),
            ok_loc,
            dst_ptr,
            total,
            MirOperand::ConstI64(0),
        )
    }

    pub(super) fn lower_fmt_concat_u64(
        &mut self,
        args: &[CallArg],
    ) -> Result<LoweredVal, LowerError> {
        if args.len() < 3 {
            return Err(err(
                "`fmt::concat_u64(mut p, prefix, n)` requires 3 arguments",
            ));
        }
        let pool_mir = self.extract_pool_arg(&args[0], "fmt::concat_u64")?;
        let pv = self.lower_expr(&args[1].expr, None)?;
        if !matches!(pv.ty(), ResolvedTy::Str | ResolvedTy::StrLit) {
            return Err(err("formatting requires Str"));
        }
        let (pp, pl) = self.ensure_bytes_parts(pv)?;
        let nv = self.lower_expr(&args[2].expr, Some(&ResolvedTy::Int(IntKind::I64)))?;
        let LoweredVal::Scalar { op: n_op, .. } = nv else {
            return Err(err("`fmt::concat_u64` integer argument must be scalar"));
        };

        // Scratch buffer for reversed decimal ASCII digits (max 20 digits for 64-bit int).
        let digits = self.fresh_local("fnum_dig", MirType::PtrI64);
        self.emit(MirStmt::StackAllocWords {
            dst: digits.clone(),
            words: 24,
        });
        let cur = self.fresh_local("fnum_cur", MirType::I64);
        let is_neg = self.fresh_local("fnum_neg", MirType::I64);
        let dc = self.fresh_local("fnum_dc", MirType::I64);

        self.emit(MirStmt::Assign {
            dst: cur.clone(),
            val: n_op,
        });
        self.emit(MirStmt::Assign {
            dst: is_neg.clone(),
            val: MirOperand::ConstI64(0),
        });
        self.emit(MirStmt::Assign {
            dst: dc.clone(),
            val: MirOperand::ConstI64(0),
        });

        let neg_bb = self.fresh_bb("fnum_is_neg");
        let zero_chk = self.fresh_bb("fnum_zchk");
        let zero_bb = self.fresh_bb("fnum_zero");
        let dig_hdr = self.fresh_bb("fnum_dhdr");
        let dig_body = self.fresh_bb("fnum_dbody");
        let alloc_bb = self.fresh_bb("fnum_alloc");

        self.terminate(MirTerminator::BranchCmp {
            lhs: MirOperand::Local(cur.clone()),
            cmp: MirCmp::Lt,
            rhs: MirOperand::ConstI64(0),
            then_bb: neg_bb.clone(),
            else_bb: zero_chk.clone(),
        });

        self.start_block(neg_bb);
        self.emit(MirStmt::Assign {
            dst: is_neg.clone(),
            val: MirOperand::ConstI64(1),
        });
        self.emit(MirStmt::BinOp {
            dst: cur.clone(),
            op: MirBinOp::Sub,
            lhs: MirOperand::ConstI64(0),
            rhs: MirOperand::Local(cur.clone()),
            nsw: false,
        });
        self.terminate(MirTerminator::Jump(dig_hdr.clone()));

        self.start_block(zero_chk);
        self.terminate(MirTerminator::BranchCmp {
            lhs: MirOperand::Local(cur.clone()),
            cmp: MirCmp::Eq,
            rhs: MirOperand::ConstI64(0),
            then_bb: zero_bb.clone(),
            else_bb: dig_hdr.clone(),
        });

        self.start_block(zero_bb);
        self.emit(MirStmt::StoreI64 {
            base: digits.clone(),
            idx: MirOperand::ConstI64(0),
            val: MirOperand::ConstI64(48), // '0'
            bounds_proven: true,
        });
        self.emit(MirStmt::Assign {
            dst: dc.clone(),
            val: MirOperand::ConstI64(1),
        });
        self.terminate(MirTerminator::Jump(alloc_bb.clone()));

        self.start_block(dig_hdr.clone());
        self.terminate(MirTerminator::BranchCmp {
            lhs: MirOperand::Local(cur.clone()),
            cmp: MirCmp::Gt,
            rhs: MirOperand::ConstI64(0),
            then_bb: dig_body.clone(),
            else_bb: alloc_bb.clone(),
        });

        self.start_block(dig_body);
        let rem = self.fresh_local("fnum_rem", MirType::I64);
        let ascii = self.fresh_local("fnum_asc", MirType::I64);
        self.emit(MirStmt::BinOp {
            dst: rem.clone(),
            op: MirBinOp::Rem,
            lhs: MirOperand::Local(cur.clone()),
            rhs: MirOperand::ConstI64(10),
            nsw: false,
        });
        self.emit(MirStmt::BinOp {
            dst: ascii.clone(),
            op: MirBinOp::Add,
            lhs: MirOperand::Local(rem),
            rhs: MirOperand::ConstI64(48),
            nsw: false,
        });
        self.emit(MirStmt::StoreI64 {
            base: digits.clone(),
            idx: MirOperand::Local(dc.clone()),
            val: MirOperand::Local(ascii),
            bounds_proven: true,
        });
        self.emit(MirStmt::BinOp {
            dst: dc.clone(),
            op: MirBinOp::Add,
            lhs: MirOperand::Local(dc.clone()),
            rhs: MirOperand::ConstI64(1),
            nsw: true,
        });
        self.emit(MirStmt::BinOp {
            dst: cur.clone(),
            op: MirBinOp::Div,
            lhs: MirOperand::Local(cur),
            rhs: MirOperand::ConstI64(10),
            nsw: false,
        });
        self.terminate(MirTerminator::Jump(dig_hdr));

        self.start_block(alloc_bb);
        let tot1 = self.fresh_local("fnum_t1", MirType::I64);
        let total = self.fresh_local("fnum_tot", MirType::I64);
        self.emit(MirStmt::BinOp {
            dst: tot1.clone(),
            op: MirBinOp::Add,
            lhs: MirOperand::Local(pl.clone()),
            rhs: MirOperand::Local(is_neg.clone()),
            nsw: false,
        });
        self.emit(MirStmt::BinOp {
            dst: total.clone(),
            op: MirBinOp::Add,
            lhs: MirOperand::Local(tot1),
            rhs: MirOperand::Local(dc.clone()),
            nsw: false,
        });

        let ok_loc = self.fresh_local("fnum_ok", MirType::I64);
        let dst_ptr = self.fresh_local("fnum_ptr", MirType::PtrI64);
        self.emit(MirStmt::PoolAllocU8 {
            pool: pool_mir,
            len: MirOperand::Local(total.clone()),
            dst_ok: ok_loc.clone(),
            dst_ptr: dst_ptr.clone(),
            fallible: true,
        });

        let cp_p_init = self.fresh_bb("fnum_p_init");
        let cp_p_hdr = self.fresh_bb("fnum_p_hdr");
        let cp_p_body = self.fresh_bb("fnum_p_body");
        let sign_chk = self.fresh_bb("fnum_sign_chk");
        let write_sign = self.fresh_bb("fnum_wsign");
        let cp_d_init = self.fresh_bb("fnum_d_init");
        let cp_d_hdr = self.fresh_bb("fnum_d_hdr");
        let cp_d_body = self.fresh_bb("fnum_d_body");
        let done_bb = self.fresh_bb("fnum_done");

        let pos = self.fresh_local("fnum_pos", MirType::I64);
        let k = self.fresh_local("fnum_k", MirType::I64);

        self.terminate(MirTerminator::BranchCmp {
            lhs: MirOperand::Local(ok_loc.clone()),
            cmp: MirCmp::Ne,
            rhs: MirOperand::ConstI64(0),
            then_bb: cp_p_init.clone(),
            else_bb: done_bb.clone(),
        });

        self.start_block(cp_p_init);
        self.emit(MirStmt::Assign {
            dst: pos.clone(),
            val: MirOperand::ConstI64(0),
        });
        self.terminate(MirTerminator::Jump(cp_p_hdr.clone()));

        self.start_block(cp_p_hdr.clone());
        self.terminate(MirTerminator::BranchCmp {
            lhs: MirOperand::Local(pos.clone()),
            cmp: MirCmp::Lt,
            rhs: MirOperand::Local(pl),
            then_bb: cp_p_body.clone(),
            else_bb: sign_chk.clone(),
        });

        self.start_block(cp_p_body);
        let pch = self.fresh_local("fnum_pc", MirType::I64);
        self.emit(MirStmt::LoadU8 {
            dst: pch.clone(),
            base: pp,
            idx: MirOperand::Local(pos.clone()),
        });
        self.emit(MirStmt::StoreU8 {
            base: dst_ptr.clone(),
            idx: MirOperand::Local(pos.clone()),
            val: MirOperand::Local(pch),
        });
        self.emit(MirStmt::BinOp {
            dst: pos.clone(),
            op: MirBinOp::Add,
            lhs: MirOperand::Local(pos.clone()),
            rhs: MirOperand::ConstI64(1),
            nsw: true,
        });
        self.terminate(MirTerminator::Jump(cp_p_hdr));

        self.start_block(sign_chk);
        self.terminate(MirTerminator::BranchCmp {
            lhs: MirOperand::Local(is_neg),
            cmp: MirCmp::Ne,
            rhs: MirOperand::ConstI64(0),
            then_bb: write_sign.clone(),
            else_bb: cp_d_init.clone(),
        });

        self.start_block(write_sign);
        self.emit(MirStmt::StoreU8 {
            base: dst_ptr.clone(),
            idx: MirOperand::Local(pos.clone()),
            val: MirOperand::ConstI64(45), // '-'
        });
        self.emit(MirStmt::BinOp {
            dst: pos.clone(),
            op: MirBinOp::Add,
            lhs: MirOperand::Local(pos.clone()),
            rhs: MirOperand::ConstI64(1),
            nsw: true,
        });
        self.terminate(MirTerminator::Jump(cp_d_init.clone()));

        self.start_block(cp_d_init);
        self.emit(MirStmt::Assign {
            dst: k.clone(),
            val: MirOperand::ConstI64(0),
        });
        self.terminate(MirTerminator::Jump(cp_d_hdr.clone()));

        self.start_block(cp_d_hdr.clone());
        self.terminate(MirTerminator::BranchCmp {
            lhs: MirOperand::Local(k.clone()),
            cmp: MirCmp::Lt,
            rhs: MirOperand::Local(dc.clone()),
            then_bb: cp_d_body.clone(),
            else_bb: done_bb.clone(),
        });

        self.start_block(cp_d_body);
        let rev1 = self.fresh_local("fnum_r1", MirType::I64);
        let rev_idx = self.fresh_local("fnum_ri", MirType::I64);
        let dch = self.fresh_local("fnum_dc_c", MirType::I64);
        self.emit(MirStmt::BinOp {
            dst: rev1.clone(),
            op: MirBinOp::Sub,
            lhs: MirOperand::Local(dc.clone()),
            rhs: MirOperand::ConstI64(1),
            nsw: false,
        });
        self.emit(MirStmt::BinOp {
            dst: rev_idx.clone(),
            op: MirBinOp::Sub,
            lhs: MirOperand::Local(rev1),
            rhs: MirOperand::Local(k.clone()),
            nsw: false,
        });
        self.emit(MirStmt::LoadI64 {
            dst: dch.clone(),
            base: digits,
            idx: MirOperand::Local(rev_idx),
            bounds_proven: true,
        });
        self.emit(MirStmt::StoreU8 {
            base: dst_ptr.clone(),
            idx: MirOperand::Local(pos.clone()),
            val: MirOperand::Local(dch),
        });
        self.emit(MirStmt::BinOp {
            dst: pos.clone(),
            op: MirBinOp::Add,
            lhs: MirOperand::Local(pos),
            rhs: MirOperand::ConstI64(1),
            nsw: true,
        });
        self.emit(MirStmt::BinOp {
            dst: k.clone(),
            op: MirBinOp::Add,
            lhs: MirOperand::Local(k),
            rhs: MirOperand::ConstI64(1),
            nsw: true,
        });
        self.terminate(MirTerminator::Jump(cp_d_hdr));

        self.start_block(done_bb);
        self.view_result(
            Self::result_bytes_ty(ResolvedTy::Str),
            ok_loc,
            dst_ptr,
            total,
            MirOperand::ConstI64(0),
        )
    }
}
