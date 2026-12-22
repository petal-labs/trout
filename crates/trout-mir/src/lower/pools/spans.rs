use super::*;

impl FnLowerer<'_> {
    pub(in crate::lower) fn element_bytes(&self, elem: &ResolvedTy) -> Result<i64, LowerError> {
        if *elem == ResolvedTy::Int(IntKind::U8) {
            return Ok(1);
        }
        self.index
            .word_count(elem)?
            .max(1)
            .checked_mul(8)
            .and_then(|n| i64::try_from(n).ok())
            .ok_or_else(|| err("element layout too large"))
    }

    pub(in crate::lower) fn load_element(
        &mut self,
        ptr: &str,
        elem: &ResolvedTy,
    ) -> Result<LoweredVal, LowerError> {
        if *elem == ResolvedTy::Int(IntKind::U8) {
            let dst = self.fresh_local("byte", MirType::I64);
            self.load_indexed_int(&dst, ptr, C(0), true);
            return Ok(LoweredVal::Scalar {
                op: Local(dst),
                ty: elem.clone(),
            });
        }
        self.load_val_from_words(ptr, 0, elem)
    }

    pub(in crate::lower) fn store_element(
        &mut self,
        ptr: &str,
        val: &LoweredVal,
        elem: &ResolvedTy,
    ) -> Result<(), LowerError> {
        if *elem == ResolvedTy::Int(IntKind::U8) {
            let LoweredVal::Scalar { op, .. } = val else {
                return Err(err("expected u8"));
            };
            self.emit(MirStmt::StoreU8 {
                base: ptr.into(),
                idx: C(0),
                val: op.clone(),
            });
            return Ok(());
        }
        self.store_val_into_words(val, ptr, 0)
    }

    pub(super) fn append_slice(
        &mut self,
        s: &Storage,
        elem: &ResolvedTy,
        arg: &CallArg,
    ) -> Result<LoweredVal, LowerError> {
        let value = self.lower_expr(&arg.expr, None)?;
        let LoweredVal::AggregatePtr {
            ptr_local,
            ty: ResolvedTy::Slice(source),
        } = value
        else {
            return Err(err("expected a slice"));
        };
        if *source != *elem {
            return Err(err("slice element type mismatch"));
        }
        let data = self.fresh_local("source", MirType::PtrI64);
        self.emit(MirStmt::LoadPtr {
            dst: data.clone(),
            base: ptr_local.clone(),
            idx: C(0),
        });
        let length = self.word(&ptr_local, 1);
        let start = self.table_op(s, table::CLAIM, length.clone(), C(0));
        let ok = self.compare(start.clone(), MirCmp::Ge, C(0));
        let token = ResolvedTy::Span(Box::new(elem.clone()));
        self.tagged("Result", &token, ok, |this| {
            let dest = this.element_address(s, elem, start.clone())?;
            this.copy_elements(elem, &data, &dest, length.clone())?;
            this.token(s, &token, start, length)
        })
    }

    fn copy_elements(
        &mut self,
        elem: &ResolvedTy,
        src: &str,
        dest: &str,
        len: MirOperand,
    ) -> Result<(), LowerError> {
        let idx = self.fresh_local("copy_i", MirType::I64);
        self.emit(MirStmt::Assign {
            dst: idx.clone(),
            val: C(0),
        });
        let test = self.fresh_bb("copy_test");
        let body = self.fresh_bb("copy_element");
        let done = self.fresh_bb("copied");
        self.start_block(test.clone());
        let more = self.compare(Local(idx.clone()), MirCmp::Lt, len);
        self.branch(more, &body, &done);
        self.start_block(body);
        let size = self.element_bytes(elem)?;
        let offset = self.math(MirBinOp::Mul, Local(idx.clone()), C(size));
        let from = self.ptr_offset(src, offset.clone());
        let to = self.ptr_offset(dest, offset);
        let value = self.load_element(&from, elem)?;
        self.store_element(&to, &value, elem)?;
        let next = self.math(MirBinOp::Add, Local(idx.clone()), C(1));
        self.emit(MirStmt::Assign {
            dst: idx,
            val: next,
        });
        self.terminate(MirTerminator::Jump(test));
        self.start_block(done);
        Ok(())
    }

    pub(super) fn view_span(
        &mut self,
        s: &Storage,
        elem: &ResolvedTy,
        arg: &CallArg,
    ) -> Result<LoweredVal, LowerError> {
        let (id, start, len) = self.read_key(arg, &ResolvedTy::Span(Box::new(elem.clone())))?;
        let owner = self.word(&s.base, 0);
        let same = self.compare(id, MirCmp::Eq, owner);
        let live = self.word(&s.base, 2);
        let remaining = self.math(MirBinOp::Sub, live, start.clone());
        let fits = self.compare(len.clone(), MirCmp::Le, remaining);
        let ok = self.math(MirBinOp::BitAnd, same, fits);
        let ty = ResolvedTy::Slice(Box::new(elem.clone()));
        self.tagged("Option", &ty, ok, |this| {
            let data = this.element_address(s, elem, start)?;
            let hdr = this.alloc_aggregate("span_view", &ty)?;
            this.emit(MirStmt::StorePtr {
                base: hdr.clone(),
                idx: C(0),
                val: Local(data),
            });
            this.put_word(&hdr, 1, len);
            Ok(LoweredVal::AggregatePtr {
                ptr_local: hdr,
                ty: ty.clone(),
            })
        })
    }
}
