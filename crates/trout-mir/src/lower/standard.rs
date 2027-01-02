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
        if path == "core::thread_payload_bytes"
            && let [arg] = args
        {
            let ty = self.lower_expr(&arg.expr, None)?.ty();
            self.index.thread_value(&ty)?;
            return Ok(Some(integer(C((self.index.word_count(&ty)? * 8) as i64))));
        }
        if path == "core::thread_pair" {
            return self.thread_pair(args).map(Some);
        }
        if let Some(op) = trout_runtime::standard_io::Op::named(path) {
            return self.buffer_op(op, args).map(Some);
        }
        let v = match (path, args) {
            ("core::fs_mmap_view", [handle]) => self.mapped_bytes(handle)?,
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
            ("core::hmac_sha384", _) => {
                self.crypto_buffers(args, &[Op::Hmac384Key, Op::Hmac384Message, Op::Hmac384Tag])?
            }
            ("core::hmac_sha384_verify", _) => self.crypto_buffers(
                args,
                &[Op::Hmac384Key, Op::Hmac384Message, Op::Hmac384Verify],
            )?,
            ("core::hmac_sha512", _) => {
                self.crypto_buffers(args, &[Op::Hmac512Key, Op::Hmac512Message, Op::Hmac512Tag])?
            }
            ("core::hmac_sha512_verify", _) => self.crypto_buffers(
                args,
                &[Op::Hmac512Key, Op::Hmac512Message, Op::Hmac512Verify],
            )?,
            ("core::hkdf_sha512_expand", _) => {
                self.crypto_buffers(args, &[Op::Hkdf512Prk, Op::Hkdf512Info, Op::Hkdf512Output])?
            }
            ("core::hkdf_sha512", _) => self.crypto_buffers(
                args,
                &[
                    Op::Hmac512Key,
                    Op::Hkdf512Ikm,
                    Op::Hkdf512Info,
                    Op::Hkdf512Output,
                ],
            )?,
            ("core::chacha20_poly1305_seal", [p, inputs @ ..]) => {
                self.aead_bytes(p, inputs, Op::AeadPlaintext)?
            }
            ("core::chacha20_poly1305_open", [p, inputs @ ..]) => {
                self.aead_bytes(p, inputs, Op::AeadCiphertext)?
            }
            ("core::aes256_gcm_seal", [p, inputs @ ..]) => {
                self.aes_gcm_bytes(p, inputs, Op::AesGcmPlaintext)?
            }
            ("core::aes256_gcm_open", [p, inputs @ ..]) => {
                self.aes_gcm_bytes(p, inputs, Op::AesGcmCiphertext)?
            }
            ("core::argon2id_hash", _) => self.argon2id_buffers(args)?,
            ("core::ed25519_sign", _) => {
                self.handle_sign_buffers(args, Op::Ed25519SignMsg, Op::Ed25519SignOut)?
            }
            ("core::ed25519_verify", _) => self.crypto_buffers(
                args,
                &[
                    Op::Ed25519VerifyKey,
                    Op::Ed25519VerifyMsg,
                    Op::Ed25519VerifySig,
                ],
            )?,
            ("core::ecdsa_p256_sign", _) => {
                self.handle_sign_buffers(args, Op::EcdsaP256SignMsg, Op::EcdsaP256SignOut)?
            }
            ("core::ecdsa_p256_verify", _) => self.crypto_buffers(
                args,
                &[
                    Op::EcdsaP256VerifyKey,
                    Op::EcdsaP256VerifyMsg,
                    Op::EcdsaP256VerifySig,
                ],
            )?,
            ("core::ecdsa_p384_sign", _) => {
                self.handle_sign_buffers(args, Op::EcdsaP384SignMsg, Op::EcdsaP384SignOut)?
            }
            ("core::ecdsa_p384_verify", _) => self.crypto_buffers(
                args,
                &[
                    Op::EcdsaP384VerifyKey,
                    Op::EcdsaP384VerifyMsg,
                    Op::EcdsaP384VerifySig,
                ],
            )?,
            ("core::x25519_diffie_hellman", [p, handle, peer]) => {
                self.x25519_dh_bytes(p, handle, peer)?
            }
            ("core::ml_dsa65_sign", _) => {
                self.handle_sign_buffers(args, Op::MlDsa65SignMsg, Op::MlDsa65SignOut)?
            }
            ("core::ml_dsa65_verify", _) => self.crypto_buffers(
                args,
                &[
                    Op::MlDsa65VerifyKey,
                    Op::MlDsa65VerifyMsg,
                    Op::MlDsa65VerifySig,
                ],
            )?,
            ("core::ml_dsa87_sign", _) => {
                self.handle_sign_buffers(args, Op::MlDsa87SignMsg, Op::MlDsa87SignOut)?
            }
            ("core::ml_dsa87_verify", _) => self.crypto_buffers(
                args,
                &[
                    Op::MlDsa87VerifyKey,
                    Op::MlDsa87VerifyMsg,
                    Op::MlDsa87VerifySig,
                ],
            )?,
            ("core::is_unsigned", [k]) => {
                let unsigned = match self.lower_expr(&k.expr, None)?.ty() {
                    ResolvedTy::Int(kind) => matches!(
                        kind,
                        IntKind::U8 | IntKind::U16 | IntKind::U32 | IntKind::U64 | IntKind::Usize
                    ),
                    ResolvedTy::U128 => true,
                    ResolvedTy::I128 => false,
                    _ => return Err(err("expected integer")),
                };
                LoweredVal::Scalar {
                    op: C(unsigned.into()),
                    ty: ResolvedTy::Int(IntKind::Bool),
                }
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
            ("core::bits_f32", [v]) => self.lower_f32_bits(v)?,
            ("core::from_bits_f32", [v]) => self.lower_f32_from_bits(v)?,
            (
                "core::leading_zeros"
                | "core::trailing_zeros"
                | "core::count_ones"
                | "core::swap_bytes",
                [v],
            ) => {
                let val = self.lower_expr(&v.expr, None)?;
                let name = path.strip_prefix("core::").unwrap_or(path);
                self.lower_bit_intrinsic(name, val, None)?
            }
            ("core::rotate_left" | "core::rotate_right", [v, shift]) => {
                let val = self.lower_expr(&v.expr, None)?;
                let sh = self.int_expr(&shift.expr)?;
                let name = path.strip_prefix("core::").unwrap_or(path);
                self.lower_bit_intrinsic(name, val, Some(sh))?
            }
            _ => return Ok(None),
        };
        Ok(Some(v))
    }

    pub(super) fn lower_bit_intrinsic(
        &mut self,
        name: &str,
        val: LoweredVal,
        shift: Option<MirOperand>,
    ) -> Result<LoweredVal, LowerError> {
        if val.ty().is_int128() {
            return self.lower_i128_bit_intrinsic(name, val, shift);
        }
        let LoweredVal::Scalar {
            op,
            ty: ResolvedTy::Int(kind),
        } = val
        else {
            return Err(err(format!("`{name}` requires an integer operand")));
        };
        if kind == IntKind::Bool {
            return Err(err(format!("`{name}` requires an integer operand")));
        }
        let width = kind.bit_width();
        let mask = kind.width_mask();
        let emit_un = |this: &mut Self, uop: MirBitUnOp, v: MirOperand| -> MirOperand {
            let dst = this.fresh_local("bit", MirType::I64);
            this.emit(MirStmt::BitUnOp {
                dst: dst.clone(),
                op: uop,
                val: v,
            });
            Local(dst)
        };
        match name {
            "leading_zeros" => {
                let input = match (mask, kind.is_signed()) {
                    (Some(m), true) => self.math(MirBinOp::BitAnd, op, C(m)),
                    _ => op,
                };
                let raw = emit_un(self, MirBitUnOp::Clz, input);
                let out = if width < 64 {
                    self.math(MirBinOp::Sub, raw, C(i64::from(64 - width)))
                } else {
                    raw
                };
                Ok(integer(out))
            }
            "trailing_zeros" => {
                let input = if width < 64 {
                    self.math(MirBinOp::BitOr, op, C(1_i64 << width))
                } else {
                    op
                };
                Ok(integer(emit_un(self, MirBitUnOp::Ctz, input)))
            }
            "count_ones" => {
                let input = match (mask, kind.is_signed()) {
                    (Some(m), true) => self.math(MirBinOp::BitAnd, op, C(m)),
                    _ => op,
                };
                Ok(integer(emit_un(self, MirBitUnOp::Popcnt, input)))
            }
            "swap_bytes" => {
                let out = if width == 8 {
                    op
                } else {
                    let swapped = emit_un(self, MirBitUnOp::Bswap, op);
                    if width < 64 {
                        let shift_op = if kind.is_signed() {
                            MirBinOp::Shr
                        } else {
                            MirBinOp::UShr
                        };
                        self.math(shift_op, swapped, C(i64::from(64 - width)))
                    } else {
                        swapped
                    }
                };
                Ok(LoweredVal::Scalar {
                    op: out,
                    ty: ResolvedTy::Int(kind),
                })
            }
            "rotate_left" | "rotate_right" => {
                let Some(sh) = shift else {
                    return Err(err(format!("`{name}` requires a rotation count")));
                };
                let left = name == "rotate_left";
                let out = if width == 64 {
                    self.math(if left { MirBinOp::Rotl } else { MirBinOp::Rotr }, op, sh)
                } else if width == 32 {
                    let wrapped = self.math(
                        if left {
                            MirBinOp::Rotl32
                        } else {
                            MirBinOp::Rotr32
                        },
                        op,
                        sh,
                    );
                    if kind.is_signed() {
                        let pad = C(32);
                        let lifted = self.math(MirBinOp::Shl, wrapped, pad.clone());
                        self.math(MirBinOp::Shr, lifted, pad)
                    } else {
                        wrapped
                    }
                } else {
                    let m = mask.expect("narrow integer has width mask");
                    let masked = if kind.is_signed() {
                        self.math(MirBinOp::BitAnd, op, C(m))
                    } else {
                        op
                    };
                    let k = self.math(MirBinOp::BitAnd, sh, C(i64::from(width - 1)));
                    let inv = self.math(MirBinOp::Sub, C(i64::from(width)), k.clone());
                    let combined = if left {
                        let hi = self.math(MirBinOp::Shl, masked.clone(), k);
                        let lo = self.math(MirBinOp::UShr, masked, inv);
                        self.math(MirBinOp::BitOr, hi, lo)
                    } else {
                        let lo = self.math(MirBinOp::UShr, masked.clone(), k);
                        let hi = self.math(MirBinOp::Shl, masked, inv);
                        self.math(MirBinOp::BitOr, lo, hi)
                    };
                    let wrapped = self.math(MirBinOp::BitAnd, combined, C(m));
                    if kind.is_signed() {
                        let pad = C(i64::from(64 - width));
                        let lifted = self.math(MirBinOp::Shl, wrapped, pad.clone());
                        self.math(MirBinOp::Shr, lifted, pad)
                    } else {
                        wrapped
                    }
                };
                Ok(LoweredVal::Scalar {
                    op: out,
                    ty: ResolvedTy::Int(kind),
                })
            }
            _ => Err(err(format!("unknown bit intrinsic `{name}`"))),
        }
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
                "incompatible value for slice element `{elem}`"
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
            let source = &x.expr;
            let x = self.lower_expr(source, Some(&elem))?;
            Self::check_element_type(&elem, &x)?;
            self.store_through(&v.expr, &x, Some(source));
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
