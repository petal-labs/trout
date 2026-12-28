use super::*;

impl FnLowerer<'_> {
    pub(super) fn runtime_call(
        &mut self,
        name: &str,
        ret_ty: MirType,
        args: Vec<(MirOperand, MirType)>,
    ) -> MirOperand {
        self.index
            .runtime_fns
            .entry(name.to_owned())
            .or_insert_with(|| MirExternFn {
                name: name.into(),
                params: args.iter().map(|(_, ty)| *ty).collect(),
                ret_ty,
            });
        let dst = (ret_ty != MirType::Unit).then(|| self.fresh_local("runtime", ret_ty));
        self.emit(MirStmt::Call {
            dst: dst.clone(),
            callee: name.into(),
            args,
        });
        dst.map(MirOperand::Local)
            .unwrap_or(MirOperand::ConstI64(0))
    }

    pub(super) fn check_index(&mut self, header: &str, idx: &MirOperand, span: trout_syntax::Span) {
        if self.proven_indexes.contains(&(span.start, span.end)) {
            return;
        }
        let len = self.fresh_local("bound", MirType::I64);
        self.emit(MirStmt::LoadI64 {
            dst: len.clone(),
            base: header.into(),
            idx: MirOperand::ConstI64(1),
            bounds_proven: true,
        });
        for (cmp, rhs) in [
            (MirCmp::Ge, MirOperand::ConstI64(0)),
            (MirCmp::Lt, MirOperand::Local(len)),
        ] {
            let ok = self.fresh_local("index_ok", MirType::I64);
            self.emit(MirStmt::Cmp {
                dst: ok.clone(),
                lhs: idx.clone(),
                cmp,
                rhs,
            });
            self.emit_trap_if_zero(MirOperand::Local(ok), 105);
        }
    }

    pub(super) fn load_indexed_int(
        &mut self,
        dst: &str,
        base: &str,
        idx: MirOperand,
        packed: bool,
    ) {
        self.emit(if packed {
            MirStmt::LoadU8 {
                dst: dst.into(),
                base: base.into(),
                idx,
            }
        } else {
            MirStmt::LoadI64 {
                dst: dst.into(),
                base: base.into(),
                idx,
                bounds_proven: true,
            }
        });
    }
}

impl FnLowerer<'_> {
    pub(super) fn scalar_arg(&mut self, args: &[CallArg]) -> Result<MirOperand, LowerError> {
        let [arg] = args else {
            return Err(err("expected one integer argument"));
        };
        let val = self.lower_expr(&arg.expr, Some(&ResolvedTy::Int(IntKind::I64)))?;
        match val {
            LoweredVal::Scalar {
                op,
                ty: ResolvedTy::Int(_),
            } => Ok(op),
            _ => Err(err("expected integer")),
        }
    }

    pub(super) fn word(&mut self, base: &str, offset: i64) -> MirOperand {
        let dst = self.fresh_local("word", MirType::I64);
        self.emit(MirStmt::LoadI64 {
            dst: dst.clone(),
            base: base.into(),
            idx: MirOperand::ConstI64(offset),
            bounds_proven: true,
        });
        MirOperand::Local(dst)
    }

    pub(super) fn put_word(&mut self, base: &str, offset: i64, val: MirOperand) {
        self.emit(MirStmt::StoreI64 {
            base: base.into(),
            idx: MirOperand::ConstI64(offset),
            val,
            bounds_proven: true,
        });
    }

    pub(super) fn math(&mut self, op: MirBinOp, lhs: MirOperand, rhs: MirOperand) -> MirOperand {
        let dst = self.fresh_local("size", MirType::I64);
        self.emit(MirStmt::BinOp {
            dst: dst.clone(),
            op,
            lhs,
            rhs,
            nsw: false,
        });
        MirOperand::Local(dst)
    }

    pub(super) fn compare(&mut self, lhs: MirOperand, cmp: MirCmp, rhs: MirOperand) -> MirOperand {
        let dst = self.fresh_local("predicate", MirType::I64);
        self.emit(MirStmt::Cmp {
            dst: dst.clone(),
            lhs,
            cmp,
            rhs,
        });
        MirOperand::Local(dst)
    }

    pub(super) fn nonnull(&mut self, ptr: &MirOperand) -> MirOperand {
        let dst = self.fresh_local("nonnull", MirType::I64);
        self.emit(MirStmt::PtrNonNull {
            dst: dst.clone(),
            ptr: ptr.clone(),
        });
        MirOperand::Local(dst)
    }

    pub(super) fn ptr_offset(&mut self, base: &str, bytes: MirOperand) -> String {
        if bytes == MirOperand::ConstI64(0) {
            return base.into();
        }
        let dst = self.fresh_local("address", MirType::PtrI64);
        self.emit(MirStmt::PtrOffset {
            dst: dst.clone(),
            base: base.into(),
            bytes,
        });
        dst
    }

    pub(super) fn map_owner(&mut self) -> String {
        if let Some(Some(owner)) = self.regions.scopes.last() {
            return owner.clone();
        }
        let owner = self.fresh_local("mapping_list", MirType::PtrI64);
        self.inject_entry_stmt(MirStmt::StoreI64 {
            base: owner.clone(),
            idx: MirOperand::ConstI64(0),
            val: MirOperand::ConstI64(0),
            bounds_proven: true,
        });
        self.inject_entry_stmt(MirStmt::StackAllocWords {
            dst: owner.clone(),
            words: 1,
        });
        self.index.runtime_fns.insert(
            "trout_rt_vm_drop".into(),
            MirExternFn {
                name: "trout_rt_vm_drop".into(),
                params: vec![MirType::PtrI64],
                ret_ty: MirType::Unit,
            },
        );
        *self
            .regions
            .scopes
            .last_mut()
            .expect("mapping inside a lexical block") = Some(owner.clone());
        owner
    }

    pub(super) fn return_mapping_owner(&mut self) -> String {
        if !self.index.owns_pool(&self.ret_ty) {
            return self.map_owner();
        }
        self.inline
            .last()
            .and_then(|frame| frame.mapping_owner.clone())
            .unwrap_or_else(|| "out_owner".into())
    }

    pub(super) fn pass_mapping_owner(
        &mut self,
        ty: &ResolvedTy,
        args: &mut Vec<(MirOperand, MirType)>,
    ) {
        if self.index.owns_pool(ty) {
            let owner = self.return_mapping_owner();
            args.push((MirOperand::Local(owner), MirType::PtrI64));
        }
    }

    pub(super) fn vm_map(&mut self, size: MirOperand, owned_result: bool) -> MirOperand {
        let owner = if owned_result {
            self.return_mapping_owner()
        } else {
            self.map_owner()
        };
        self.runtime_call(
            "trout_rt_vm_map",
            MirType::PtrI64,
            vec![
                (MirOperand::Local(owner), MirType::PtrI64),
                (size, MirType::I64),
            ],
        )
    }

    pub(super) fn init_stack_header(&mut self, header: &str, base: MirOperand, cap: MirOperand) {
        self.emit(MirStmt::StorePtr {
            base: header.into(),
            idx: MirOperand::ConstI64(0),
            val: base,
        });
        self.put_word(header, 1, cap);
        self.put_word(header, 2, MirOperand::ConstI64(0));
    }

    pub(super) fn pool_header(&mut self, b: &VarBinding) -> String {
        if b.ty != ResolvedTy::Chunk {
            return b.mir_name.clone();
        }
        let header = self.fresh_local("stack_header", MirType::PtrI64);
        self.emit(MirStmt::LoadPtr {
            dst: header.clone(),
            base: b.mir_name.clone(),
            idx: MirOperand::ConstI64(0),
        });
        header
    }
}
