//! Checked representation primitives used by Trout standard modules.
use super::*;
use MirOperand::{ConstI64 as C, Local};
use trout_runtime::standard_io::Op;

impl FnLowerer<'_> {
    pub(super) fn core_primitive(
        &mut self,
        path: &str,
        args: &[CallArg],
    ) -> Result<Option<LoweredVal>, LowerError> {
        if let Some(op) = trout_runtime::standard_io::Op::named(path) {
            return self.buffer_op(op, args).map(Some);
        }
        let v = match (path, args) {
            ("core::hmac_sha256", _) => {
                self.crypto_buffers(args, &[Op::HmacKey, Op::HmacMessage, Op::HmacTag])?
            }
            ("core::hmac_sha256_verify", _) => {
                self.crypto_buffers(args, &[Op::HmacKey, Op::HmacMessage, Op::HmacVerify])?
            }
            ("core::hkdf_sha256_expand", _) => {
                self.crypto_buffers(args, &[Op::HkdfPrk, Op::HkdfInfo, Op::HkdfOutput])?
            }
            ("core::hkdf_sha256", _) => self.crypto_buffers(
                args,
                &[Op::HmacKey, Op::HkdfIkm, Op::HkdfInfo, Op::HkdfOutput],
            )?,
            ("core::chacha20_poly1305_seal", [p, inputs @ ..]) => {
                self.aead_bytes(p, inputs, Op::AeadPlaintext)?
            }
            ("core::chacha20_poly1305_open", [p, inputs @ ..]) => {
                self.aead_bytes(p, inputs, Op::AeadCiphertext)?
            }
            ("core::is_unsigned", [k]) => {
                let ResolvedTy::Int(kind) = self.lower_expr(&k.expr, None)?.ty() else {
                    return Err(err("expected integer"));
                };
                integer(C(matches!(
                    kind,
                    IntKind::U8 | IntKind::U16 | IntKind::U32 | IntKind::U64 | IntKind::Usize
                )
                .into()))
            }
            ("core::key_size", [k]) => self.key_bytes(k, None)?,
            ("core::key_octet", [k, i]) => self.key_bytes(k, Some(i))?,
            ("core::build_text", [p, n, f]) => self.build_text(p, n, f)?,
            ("core::get", [v, i]) => self.checked_element(v, i, None)?,
            ("core::set", [v, i, x]) => self.checked_element(v, i, Some(x))?,
            ("core::view", [v, lo, hi]) => self.checked_view(v, lo, hi)?,
            ("core::octet", [v, i]) => self.octet(v, i)?,
            ("core::sqrt", [_]) | ("core::mul_add", [_, _, _]) => {
                let code = C((path == "core::mul_add").into());
                let mut params = vec![(code, MirType::I64)];
                for x in args {
                    let LoweredVal::Scalar {
                        op,
                        ty: ResolvedTy::F64,
                    } = self.lower_expr(&x.expr, Some(&ResolvedTy::F64))?
                    else {
                        return Err(err("expected f64"));
                    };
                    params.push((op, MirType::F64));
                }
                LoweredVal::Scalar {
                    op: {
                        params.resize(4, (MirOperand::f64_const(0.0), MirType::F64));
                        self.runtime_call("trout_rt_float", MirType::F64, params)
                    },
                    ty: ResolvedTy::F64,
                }
            }
            ("core::bits", [v]) => {
                let LoweredVal::Scalar {
                    op,
                    ty: ResolvedTy::F64,
                } = self.lower_expr(&v.expr, Some(&ResolvedTy::F64))?
                else {
                    return Err(err("expected f64"));
                };
                let name = self.fresh_local("bits", MirType::I64);
                self.emit(MirStmt::BitcastF64ToI64 {
                    dst: name.clone(),
                    val: op,
                });
                integer(Local(name))
            }
            ("core::from_bits", [v]) => {
                let op = self.int_expr(&v.expr)?;
                let name = self.fresh_local("float", MirType::F64);
                self.emit(MirStmt::BitcastI64ToF64 {
                    dst: name.clone(),
                    val: op,
                });
                LoweredVal::Scalar {
                    op: Local(name),
                    ty: ResolvedTy::F64,
                }
            }
            _ => return Ok(None),
        };
        Ok(Some(v))
    }
    pub(super) fn check_element_type(
        elem: &ResolvedTy,
        value: &LoweredVal,
    ) -> Result<(), LowerError> {
        let actual = value.ty();
        if actual == *elem || matches!((elem, actual), (ResolvedTy::Int(_), ResolvedTy::Int(_))) {
            Ok(())
        } else {
            Err(err(format!(
                "incompatible value for slice element {elem:?}"
            )))
        }
    }
    pub(super) fn int_expr(&mut self, e: &Expr) -> Result<MirOperand, LowerError> {
        let LoweredVal::Scalar {
            op,
            ty: ResolvedTy::Int(_),
        } = self.lower_expr(e, None)?
        else {
            return Err(err("expected integer"));
        };
        Ok(op)
    }
    pub(super) fn view_parts(
        &mut self,
        e: &Expr,
    ) -> Result<(ResolvedTy, String, MirOperand, i64), LowerError> {
        let val = self.lower_expr(e, None)?;
        self.parts(val)
    }
    pub(super) fn parts(
        &mut self,
        mut val: LoweredVal,
    ) -> Result<(ResolvedTy, String, MirOperand, i64), LowerError> {
        if let LoweredVal::StrConst(s) = val {
            val = self.materialize_str_const(&s)?;
        }
        let LoweredVal::AggregatePtr { ptr_local, ty } = val else {
            return Err(err("expected slice, Str or Bytes"));
        };
        let width = match &ty {
            ResolvedTy::Str | ResolvedTy::Bytes => 1,
            ResolvedTy::Slice(t) => self.element_bytes(t)?,
            _ => return Err(err("expected slice, Str or Bytes")),
        };
        let data = self.fresh_local("view_data", MirType::PtrI64);
        self.emit(MirStmt::LoadPtr {
            dst: data.clone(),
            base: ptr_local.clone(),
            idx: C(0),
        });
        let len = self.word(&ptr_local, 1);
        Ok((ty, data, len, width))
    }
    fn checked_view(
        &mut self,
        v: &CallArg,
        lo: &CallArg,
        hi: &CallArg,
    ) -> Result<LoweredVal, LowerError> {
        let (ty, data, len, width) = self.view_parts(&v.expr)?;
        let start = self.int_expr(&lo.expr)?;
        let end = self.int_expr(&hi.expr)?;
        let low = self.compare(start.clone(), MirCmp::Ge, C(0));
        let ordered = self.compare(start.clone(), MirCmp::Le, end.clone());
        let high = self.compare(end.clone(), MirCmp::Le, len.clone());
        let ok = self.math(MirBinOp::BitAnd, low, ordered);
        let bounds = self.math(MirBinOp::BitAnd, ok, high);
        let size = self.math(MirBinOp::Sub, end.clone(), start.clone());
        let valid = if ty == ResolvedTy::Str {
            let flag = self.fresh_local("boundary", MirType::I64);
            self.emit(MirStmt::Assign {
                dst: flag.clone(),
                val: C(0),
            });
            let test = self.fresh_bb("boundaries");
            let done = self.fresh_bb("view_valid");
            self.branch(bounds, &test, &done);
            self.start_block(test);
            let left = self.boundary(&data, start.clone(), len.clone());
            let right = self.boundary(&data, end, len);
            let yes = self.math(MirBinOp::BitAnd, left, right);
            self.emit(MirStmt::Assign {
                dst: flag.clone(),
                val: yes,
            });
            self.start_block(done);
            Local(flag)
        } else {
            bounds
        };
        self.tagged("Option", &ty, valid, |this| {
            let off = this.math(MirBinOp::Mul, start, C(width));
            let ptr = this.ptr_offset(&data, off);
            let header = this.alloc_aggregate("subview", &ty)?;
            this.emit(MirStmt::StorePtr {
                base: header.clone(),
                idx: C(0),
                val: Local(ptr),
            });
            this.put_word(&header, 1, size);
            Ok(LoweredVal::AggregatePtr {
                ptr_local: header,
                ty: ty.clone(),
            })
        })
    }
    fn boundary(&mut self, data: &str, index: MirOperand, len: MirOperand) -> MirOperand {
        let dst = self.fresh_local("is_boundary", MirType::I64);
        self.emit(MirStmt::Assign {
            dst: dst.clone(),
            val: C(1),
        });
        let read = self.fresh_bb("read_lead");
        let done = self.fresh_bb("boundary_done");
        let inside = self.compare(index.clone(), MirCmp::Lt, len);
        self.branch(inside, &read, &done);
        self.start_block(read);
        let b = self.fresh_local("byte", MirType::I64);
        self.load_indexed_int(&b, data, index, true);
        let top = self.math(MirBinOp::BitAnd, Local(b), C(192));
        let lead = self.compare(top, MirCmp::Ne, C(128));
        self.emit(MirStmt::Assign {
            dst: dst.clone(),
            val: lead,
        });
        self.start_block(done);
        Local(dst)
    }
    fn checked_element(
        &mut self,
        v: &CallArg,
        i: &CallArg,
        value: Option<&CallArg>,
    ) -> Result<LoweredVal, LowerError> {
        let (ty, data, len, width) = self.view_parts(&v.expr)?;
        let elem = match ty {
            ResolvedTy::Slice(t) => *t,
            ResolvedTy::Bytes => ResolvedTy::Int(IntKind::U8),
            _ => return Err(err("expected writable bytes or a typed slice")),
        };
        let index = self.int_expr(&i.expr)?;
        let low = self.compare(index.clone(), MirCmp::Ge, C(0));
        let high = self.compare(index.clone(), MirCmp::Lt, len);
        let ok = self.math(MirBinOp::BitAnd, low, high);
        if let Some(x) = value {
            if v.mode != ParamMode::Mut {
                return Err(err("writing requires mut collection"));
            }
            let x = self.lower_expr(&x.expr, Some(&elem))?;
            Self::check_element_type(&elem, &x)?;
            Regions::check(self.value_region(&x), self.expression_region(&v.expr))?;
            let store = self.fresh_bb("store_element");
            let end = self.fresh_bb("stored");
            self.branch(ok.clone(), &store, &end);
            self.start_block(store);
            let off = self.math(MirBinOp::Mul, index, C(width));
            let addr = self.ptr_offset(&data, off);
            self.store_element(&addr, &x, &elem)?;
            self.start_block(end);
            return Ok(LoweredVal::Scalar {
                op: ok,
                ty: ResolvedTy::Int(IntKind::Bool),
            });
        }
        self.tagged("Option", &elem, ok, |this| {
            let off = this.math(MirBinOp::Mul, index, C(width));
            let addr = this.ptr_offset(&data, off);
            this.load_element(&addr, &elem)
        })
    }
    fn octet(&mut self, v: &CallArg, i: &CallArg) -> Result<LoweredVal, LowerError> {
        let (ty, ptr, len, width) = self.view_parts(&v.expr)?;
        self.octet_at(ty, ptr, len, width, i)
    }
    pub(super) fn octet_at(
        &mut self,
        ty: ResolvedTy,
        ptr: String,
        len: MirOperand,
        width: i64,
        i: &CallArg,
    ) -> Result<LoweredVal, LowerError> {
        if width != 1
            || !(matches!(ty, ResolvedTy::Str | ResolvedTy::Bytes)
                || matches!(ty,ResolvedTy::Slice(t) if *t==ResolvedTy::Int(IntKind::U8)))
        {
            return Err(err("octet requires byte storage"));
        }
        let i = self.int_expr(&i.expr)?;
        let dst = self.fresh_local("octet", MirType::I64);
        self.emit(MirStmt::Assign {
            dst: dst.clone(),
            val: C(-1),
        });
        let lo = self.compare(i.clone(), MirCmp::Ge, C(0));
        let hi = self.compare(i.clone(), MirCmp::Lt, len);
        let ok = self.math(MirBinOp::BitAnd, lo, hi);
        let read = self.fresh_bb("octet_read");
        let done = self.fresh_bb("octet_done");
        self.branch(ok, &read, &done);
        self.start_block(read);
        self.load_indexed_int(&dst, &ptr, i, true);
        self.start_block(done);
        Ok(integer(Local(dst)))
    }
}
fn integer(op: MirOperand) -> LoweredVal {
    LoweredVal::Scalar {
        op,
        ty: ResolvedTy::Int(IntKind::I64),
    }
}
