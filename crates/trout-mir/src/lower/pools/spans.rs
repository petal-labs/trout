use super::*;

/// A struct whose fields are all primitive scalars, stored in slices at the offsets,
/// alignment and size of the canonical `trout-check::layout` model.
pub(in crate::lower) struct PackedStruct {
    pub size: i64,
    pub align: i64,
    pub fields: Vec<PackedField>,
}

pub(in crate::lower) struct PackedField {
    /// Word offset of the field in the in-register (word-per-field) struct value.
    pub word: u64,
    pub byte: i64,
    pub ty: ResolvedTy,
}

impl FnLowerer<'_> {
    fn scalar_width(ty: &ResolvedTy) -> Option<i64> {
        match ty {
            ResolvedTy::Int(IntKind::Bool | IntKind::U8) => Some(1),
            ResolvedTy::Int(IntKind::I32 | IntKind::U32) | ResolvedTy::F32 => Some(4),
            ResolvedTy::Int(IntKind::I64 | IntKind::U64 | IntKind::Isize | IntKind::Usize)
            | ResolvedTy::F64 => Some(8),
            _ => None,
        }
    }

    pub(in crate::lower) fn packed_struct(&self, ty: &ResolvedTy) -> Option<PackedStruct> {
        let ResolvedTy::Struct { name, type_args } = ty else {
            return None;
        };
        let fields = self.index.struct_fields(name, type_args).ok()?;
        if fields.is_empty() {
            return None;
        }
        let (mut offset, mut align) = (0i64, 1i64);
        let mut out = Vec::new();
        for (_, fty, word) in fields {
            let width = Self::scalar_width(&fty)?;
            align = align.max(width);
            offset = (offset + width - 1) / width * width;
            out.push(PackedField {
                word,
                byte: offset,
                ty: fty,
            });
            offset += width;
        }
        Some(PackedStruct {
            size: (offset + align - 1) / align * align,
            align,
            fields: out,
        })
    }

    fn load_packed_field(
        &mut self,
        ptr: &str,
        field: &PackedField,
    ) -> Result<LoweredVal, LowerError> {
        match Self::scalar_width(&field.ty) {
            Some(1) => {
                let dst = self.fresh_local("pk_u8", MirType::I64);
                self.load_indexed_int(&dst, ptr, C(field.byte), true);
                Ok(LoweredVal::Scalar {
                    op: Local(dst),
                    ty: field.ty.clone(),
                })
            }
            Some(4) => {
                let signed = Self::packed32(&field.ty).unwrap_or(false);
                Ok(self.load_packed32(ptr, C(field.byte / 4), &field.ty, signed))
            }
            _ => self.load_val_from_words(ptr, (field.byte / 8) as u64, &field.ty),
        }
    }

    fn store_packed_field(
        &mut self,
        ptr: &str,
        field: &PackedField,
        val: &LoweredVal,
    ) -> Result<(), LowerError> {
        let LoweredVal::Scalar { op, .. } = val else {
            return Err(err("expected a scalar struct field"));
        };
        match Self::scalar_width(&field.ty) {
            Some(1) => self.emit(MirStmt::StoreU8 {
                base: ptr.into(),
                idx: C(field.byte),
                val: op.clone(),
            }),
            Some(4) => self.store_packed32(ptr, C(field.byte / 4), op.clone(), &field.ty),
            _ => return self.store_val_into_words(val, ptr, (field.byte / 8) as u64),
        }
        Ok(())
    }

    /// Packed 32-bit scalar columns: `Some(signed)` for `i32`/`u32`/`f32`.
    pub(in crate::lower) fn packed32(elem: &ResolvedTy) -> Option<bool> {
        match elem {
            ResolvedTy::Int(IntKind::I32) => Some(true),
            ResolvedTy::Int(IntKind::U32) | ResolvedTy::F32 => Some(false),
            _ => None,
        }
    }

    /// Loads packed element `idx` of `data` as a scalar of type `elem`.
    pub(in crate::lower) fn load_packed32(
        &mut self,
        data: &str,
        idx: MirOperand,
        elem: &ResolvedTy,
        signed: bool,
    ) -> LoweredVal {
        let bits = self.fresh_local("p32", MirType::I64);
        self.emit(MirStmt::LoadI32 {
            dst: bits.clone(),
            base: data.into(),
            idx,
            signed,
        });
        if elem.is_f32() {
            let dst = self.fresh_local("p32f", MirType::F32);
            self.emit(MirStmt::BitcastI64ToF32 {
                dst: dst.clone(),
                val: Local(bits),
            });
            return LoweredVal::Scalar {
                op: Local(dst),
                ty: ResolvedTy::F32,
            };
        }
        LoweredVal::Scalar {
            op: Local(bits),
            ty: elem.clone(),
        }
    }

    /// Stores scalar `val` (already of the element type) at packed element `idx`.
    pub(in crate::lower) fn store_packed32(
        &mut self,
        data: &str,
        idx: MirOperand,
        val: MirOperand,
        elem: &ResolvedTy,
    ) {
        let val = if elem.is_f32() {
            let bits = self.fresh_local("p32b", MirType::I64);
            self.emit(MirStmt::BitcastF32ToI64 {
                dst: bits.clone(),
                val,
            });
            Local(bits)
        } else {
            val
        };
        self.emit(MirStmt::StoreI32 {
            base: data.into(),
            idx,
            val,
        });
    }

    pub(in crate::lower) fn element_bytes(&self, elem: &ResolvedTy) -> Result<i64, LowerError> {
        if *elem == ResolvedTy::Int(IntKind::U8) {
            return Ok(1);
        }
        if Self::packed32(elem).is_some() {
            return Ok(4);
        }
        if let Some(packed) = self.packed_struct(elem) {
            return Ok(packed.size);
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
        if let Some(signed) = Self::packed32(elem) {
            return Ok(self.load_packed32(ptr, C(0), elem, signed));
        }
        if let Some(packed) = self.packed_struct(elem) {
            let dst = self.alloc_aggregate("agg_pk", elem)?;
            for field in &packed.fields {
                let v = self.load_packed_field(ptr, field)?;
                self.store_val_into_words(&v, &dst, field.word)?;
            }
            return Ok(LoweredVal::AggregatePtr {
                ptr_local: dst,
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
        if Self::packed32(elem).is_some() {
            let LoweredVal::Scalar { op, .. } = val else {
                return Err(err("expected a 32-bit scalar"));
            };
            self.store_packed32(ptr, C(0), op.clone(), elem);
            return Ok(());
        }
        if let Some(packed) = self.packed_struct(elem) {
            let LoweredVal::AggregatePtr { ptr_local, .. } = val else {
                return Err(err("expected a struct value"));
            };
            for field in &packed.fields {
                let v = self.load_val_from_words(ptr_local, field.word, &field.ty)?;
                self.store_packed_field(ptr, field, &v)?;
            }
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
