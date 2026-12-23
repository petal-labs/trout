//! A chunk value points to one cursor in its owner's storage, even across calls.
//! A positive allocation costs at least MIN bytes. Disjoint chunks of that size
//! have distinct floor(start / MIN) slots. Smaller chunks share immutable empty
//! cursors by capacity, since even a zero-length allocation requires the overhead.
use super::*;

const MIN: i64 = trout_check::layout::POOL_SLICE_OVERHEAD as i64;
const HEADER_BYTES: i64 = 24;

pub(super) fn header_words(cap: i64) -> Option<i64> {
    (cap / MIN).checked_add(MIN)?.checked_mul(HEADER_BYTES / 8)
}

impl FnLowerer<'_> {
    pub(super) fn shared_extent(&mut self, cap: MirOperand, payload_end: MirOperand) -> MirOperand {
        let rounded = self.math(MirBinOp::Add, payload_end, C(7));
        let first = self.math(MirBinOp::BitAnd, rounded, C(-8));
        let large = self.math(MirBinOp::Div, cap, C(MIN));
        let slots = self.math(MirBinOp::Add, large, C(MIN));
        let bytes = self.math(MirBinOp::Mul, slots, C(HEADER_BYTES));
        self.math(MirBinOp::Add, first, bytes)
    }

    fn headers(&mut self, s: &Storage) -> String {
        let prefix = self.math(MirBinOp::Mul, s.metadata.clone(), C(8));
        let end = self.math(MirBinOp::Add, prefix, s.capacity.clone());
        let padded = self.math(MirBinOp::Add, end, C(7));
        let first = self.math(MirBinOp::BitAnd, padded, C(-8));
        self.ptr_offset(&s.base, first)
    }

    pub(super) fn init_tiny_chunks(&mut self, s: &Storage) {
        let headers = self.headers(s);
        for cap in 0..MIN {
            let hdr = self.ptr_offset(&headers, C(cap * HEADER_BYTES));
            self.init_stack_header(&hdr, Local(s.base.clone()), C(cap));
        }
    }

    pub(super) fn claim_chunk(
        &mut self,
        s: &Storage,
        args: &[CallArg],
    ) -> Result<LoweredVal, LowerError> {
        let n = self.scalar_arg(args)?;
        let start = self.table_op(s, table::CLAIM, n.clone(), C(0));
        let ok = self.compare(start.clone(), MirCmp::Ge, C(0));
        self.tagged("Result", &ResolvedTy::Chunk, ok, |this| {
            let headers = this.headers(s);
            let header = this.fresh_local("child_header", MirType::PtrI64);
            let tiny = this.fresh_bb("tiny_chunk");
            let large = this.fresh_bb("writable_chunk");
            let done = this.fresh_bb("chunk_ready");
            let small = this.compare(n.clone(), MirCmp::Lt, C(MIN));
            this.branch(small, &tiny, &large);
            this.start_block(tiny);
            let slot = this.math(MirBinOp::Mul, n.clone(), C(HEADER_BYTES));
            let ptr = this.ptr_offset(&headers, slot);
            this.emit(MirStmt::Assign {
                dst: header.clone(),
                val: Local(ptr),
            });
            this.terminate(MirTerminator::Jump(done.clone()));
            this.start_block(large);
            let slot = this.math(MirBinOp::Div, start.clone(), C(MIN));
            let index = this.math(MirBinOp::Add, slot, C(MIN));
            let off = this.math(MirBinOp::Mul, index, C(HEADER_BYTES));
            let ptr = this.ptr_offset(&headers, off);
            let prefix = this.math(MirBinOp::Mul, s.metadata.clone(), C(8));
            let offset = this.math(MirBinOp::Add, prefix, start);
            let data = this.ptr_offset(&s.base, offset);
            this.init_stack_header(&ptr, Local(data), n);
            this.emit(MirStmt::Assign {
                dst: header.clone(),
                val: Local(ptr),
            });
            this.start_block(done);
            this.chunk_handle(Local(header))
        })
    }

    pub(super) fn reserve_stack(&mut self, cap: MirOperand) -> Result<LoweredVal, LowerError> {
        let base = self.fresh_local("reserved_stack", MirType::PtrI64);
        let valid = self.compare(cap.clone(), MirCmp::Ge, C(0));
        let allocate = self.fresh_bb("reserve_stack");
        let bad = self.fresh_bb("invalid_stack");
        let done = self.fresh_bb("stack_ready");
        self.branch(valid, &allocate, &bad);
        self.start_block(bad);
        self.emit(MirStmt::Assign {
            dst: base.clone(),
            val: C(0),
        });
        self.terminate(MirTerminator::Jump(done.clone()));
        self.start_block(allocate);
        // Overflow produces a negative ABI size and is rejected by vm_map.
        let bytes = self.math(MirBinOp::Add, cap.clone(), C(HEADER_BYTES));
        let map = self.vm_map(bytes, true);
        self.emit(MirStmt::Assign {
            dst: base.clone(),
            val: map,
        });
        self.start_block(done);
        let ok = self.nonnull(&Local(base.clone()));
        self.tagged("Result", &ResolvedTy::Chunk, ok, |this| {
            let data = this.ptr_offset(&base, C(HEADER_BYTES));
            this.init_stack_header(&base, Local(data), cap);
            this.chunk_handle(Local(base))
        })
    }

    pub(super) fn chunk_handle(&mut self, header: MirOperand) -> Result<LoweredVal, LowerError> {
        let ptr = self.alloc_aggregate("chunk", &ResolvedTy::Chunk)?;
        self.emit(MirStmt::StorePtr {
            base: ptr.clone(),
            idx: C(0),
            val: header,
        });
        Ok(LoweredVal::AggregatePtr {
            ptr_local: ptr,
            ty: ResolvedTy::Chunk,
        })
    }
}
