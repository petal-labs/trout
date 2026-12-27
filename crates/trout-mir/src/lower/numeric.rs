//! 128-bit integer (`i128` / `u128`) and `f32` bit-intrinsic MIR lowering helpers.
//!
//! `i128` and `u128` are lowered as 2-word aggregates `[lo: i64, hi: i64]` so that every
//! arithmetic, shift, division, cast, and formatting operation runs identically on the MIR
//! interpreter, Cranelift, LLVM native, WASI, and freestanding WebAssembly with zero
//! target-dependent compiler-rt libcalls (`__udivti3`, etc.).

use super::*;
use MirOperand::{ConstI64 as C, Local};

const MUL_U128_FN: &str = "__trout_u128_mul_ov";
const MUL_I128_FN: &str = "__trout_i128_mul_ov";
const DIVMOD_U128_FN: &str = "__trout_u128_divmod";
const F64_TO_128_FN: &str = "__trout_f64_to_128";
const PRINT_128_FN: &str = "__trout_i128_print";

pub(super) fn parse_u128_literal(raw: &str) -> Result<u128, LowerError> {
    let cleaned = raw.replace('_', "");
    let res = if let Some(h) = cleaned
        .strip_prefix("0x")
        .or_else(|| cleaned.strip_prefix("0X"))
    {
        u128::from_str_radix(h, 16)
    } else if let Some(b) = cleaned
        .strip_prefix("0b")
        .or_else(|| cleaned.strip_prefix("0B"))
    {
        u128::from_str_radix(b, 2)
    } else if let Some(o) = cleaned
        .strip_prefix("0o")
        .or_else(|| cleaned.strip_prefix("0O"))
    {
        u128::from_str_radix(o, 8)
    } else {
        cleaned.parse::<u128>()
    };
    res.map_err(|_| err(format!("invalid 128-bit integer literal `{raw}`")))
}

impl FnLowerer<'_> {
    /// Lowers `core::bits_f32(x: f32) -> u32`.
    pub(super) fn lower_f32_bits(&mut self, arg: &CallArg) -> Result<LoweredVal, LowerError> {
        let LoweredVal::Scalar {
            op,
            ty: ResolvedTy::F32,
        } = self.lower_expr(&arg.expr, Some(&ResolvedTy::F32))?
        else {
            return Err(err("`core::bits_f32` expects an `f32` argument"));
        };
        let dst = self.fresh_local("f32_bits", MirType::I64);
        self.emit(MirStmt::BitcastF32ToI64 {
            dst: dst.clone(),
            val: op,
        });
        Ok(LoweredVal::Scalar {
            op: Local(dst),
            ty: ResolvedTy::Int(IntKind::U32),
        })
    }

    /// Lowers `core::from_bits_f32(bits: u32) -> f32`.
    pub(super) fn lower_f32_from_bits(&mut self, arg: &CallArg) -> Result<LoweredVal, LowerError> {
        let op = self.int_expr(&arg.expr)?;
        let dst = self.fresh_local("f32_val", MirType::F32);
        self.emit(MirStmt::BitcastI64ToF32 {
            dst: dst.clone(),
            val: op,
        });
        Ok(LoweredVal::Scalar {
            op: Local(dst),
            ty: ResolvedTy::F32,
        })
    }

    pub(super) fn lower_i128_const_val(
        &mut self,
        bits: u128,
        ty: ResolvedTy,
    ) -> Result<LoweredVal, LowerError> {
        let lo = bits as u64 as i64;
        let hi = (bits >> 64) as u64 as i64;
        self.make_i128(C(lo), C(hi), ty)
    }

    pub(super) fn lower_i128_literal(
        &mut self,
        raw: &str,
        ty: ResolvedTy,
    ) -> Result<LoweredVal, LowerError> {
        let bits = parse_u128_literal(raw)?;
        self.lower_i128_const_val(bits, ty)
    }

    pub(super) fn load_i128_words(
        &mut self,
        val: &LoweredVal,
    ) -> Result<(MirOperand, MirOperand), LowerError> {
        let LoweredVal::AggregatePtr { ptr_local, ty } = val else {
            return Err(err("expected 128-bit integer aggregate"));
        };
        if !ty.is_int128() {
            return Err(err("expected `i128` or `u128`"));
        }
        let lo = self.word(ptr_local, 0);
        let hi = self.word(ptr_local, 1);
        Ok((lo, hi))
    }

    pub(super) fn make_i128(
        &mut self,
        lo: MirOperand,
        hi: MirOperand,
        ty: ResolvedTy,
    ) -> Result<LoweredVal, LowerError> {
        let ptr = self.alloc_aggregate("i128", &ty)?;
        self.put_word(&ptr, 0, lo);
        self.put_word(&ptr, 1, hi);
        Ok(LoweredVal::AggregatePtr { ptr_local: ptr, ty })
    }

    fn u64_lt(&mut self, a: MirOperand, b: MirOperand) -> MirOperand {
        let la = self.math(MirBinOp::BitXor, a, C(i64::MIN));
        let lb = self.math(MirBinOp::BitXor, b, C(i64::MIN));
        self.compare(la, MirCmp::Lt, lb)
    }

    /// Computes `(a + b)` with unsigned and signed overflow flags `(lo, hi, u_ov, s_ov)`.
    fn add128_flags(
        &mut self,
        a_lo: MirOperand,
        a_hi: MirOperand,
        b_lo: MirOperand,
        b_hi: MirOperand,
    ) -> (MirOperand, MirOperand, MirOperand, MirOperand) {
        let lo = self.math(MirBinOp::Add, a_lo.clone(), b_lo);
        let carry = self.u64_lt(lo.clone(), a_lo);
        let hi1 = self.math(MirBinOp::Add, a_hi.clone(), b_hi.clone());
        let hi = self.math(MirBinOp::Add, hi1.clone(), carry);
        let c1 = self.u64_lt(hi1.clone(), a_hi.clone());
        let c2 = self.u64_lt(hi.clone(), hi1);
        let u_ov = self.math(MirBinOp::BitOr, c1, c2);
        let t1 = self.math(MirBinOp::BitXor, a_hi, hi.clone());
        let t2 = self.math(MirBinOp::BitXor, b_hi, hi.clone());
        let tand = self.math(MirBinOp::BitAnd, t1, t2);
        let s_ov = self.compare(tand, MirCmp::Lt, C(0));
        (lo, hi, u_ov, s_ov)
    }

    /// Computes `(a - b)` with unsigned and signed overflow flags `(lo, hi, u_ov, s_ov)`.
    fn sub128_flags(
        &mut self,
        a_lo: MirOperand,
        a_hi: MirOperand,
        b_lo: MirOperand,
        b_hi: MirOperand,
    ) -> (MirOperand, MirOperand, MirOperand, MirOperand) {
        let borrow = self.u64_lt(a_lo.clone(), b_lo.clone());
        let lo = self.math(MirBinOp::Sub, a_lo, b_lo);
        let hi1 = self.math(MirBinOp::Sub, a_hi.clone(), b_hi.clone());
        let hi = self.math(MirBinOp::Sub, hi1.clone(), borrow.clone());
        let b1 = self.u64_lt(a_hi.clone(), b_hi.clone());
        let b2 = self.u64_lt(hi1, borrow);
        let u_ov = self.math(MirBinOp::BitOr, b1, b2);
        let t1 = self.math(MirBinOp::BitXor, a_hi.clone(), b_hi);
        let t2 = self.math(MirBinOp::BitXor, a_hi, hi.clone());
        let tand = self.math(MirBinOp::BitAnd, t1, t2);
        let s_ov = self.compare(tand, MirCmp::Lt, C(0));
        (lo, hi, u_ov, s_ov)
    }

    pub(super) fn lower_i128_unary(
        &mut self,
        op: UnaryOp,
        val: LoweredVal,
    ) -> Result<LoweredVal, LowerError> {
        let ty = val.ty();
        let (lo, hi) = self.load_i128_words(&val)?;
        match op {
            UnaryOp::Neg => {
                let (rlo, rhi, _, _) = self.sub128_flags(C(0), C(0), lo, hi);
                self.make_i128(rlo, rhi, ty)
            }
            UnaryOp::BitNot => {
                let rlo = self.math(MirBinOp::BitXor, lo, C(-1));
                let rhi = self.math(MirBinOp::BitXor, hi, C(-1));
                self.make_i128(rlo, rhi, ty)
            }
            UnaryOp::Not => Err(err("logical `!` requires a bool operand")),
        }
    }

    pub(super) fn lower_i128_cmp(
        &mut self,
        cmp: MirCmp,
        lv: &LoweredVal,
        rv: &LoweredVal,
    ) -> Result<LoweredVal, LowerError> {
        let signed = lv.ty() == ResolvedTy::I128;
        let (alo, ahi) = self.load_i128_words(lv)?;
        let (blo, bhi) = self.load_i128_words(rv)?;
        let res = match cmp {
            MirCmp::Eq => {
                let e_lo = self.compare(alo, MirCmp::Eq, blo);
                let e_hi = self.compare(ahi, MirCmp::Eq, bhi);
                self.math(MirBinOp::BitAnd, e_lo, e_hi)
            }
            MirCmp::Ne => {
                let n_lo = self.compare(alo, MirCmp::Ne, blo);
                let n_hi = self.compare(ahi, MirCmp::Ne, bhi);
                self.math(MirBinOp::BitOr, n_lo, n_hi)
            }
            MirCmp::Lt => self.cmp128_lt(alo, ahi, blo, bhi, signed),
            MirCmp::Gt => self.cmp128_lt(blo, bhi, alo, ahi, signed),
            MirCmp::Le => {
                let gt = self.cmp128_lt(blo, bhi, alo, ahi, signed);
                self.compare(gt, MirCmp::Eq, C(0))
            }
            MirCmp::Ge => {
                let lt = self.cmp128_lt(alo, ahi, blo, bhi, signed);
                self.compare(lt, MirCmp::Eq, C(0))
            }
            MirCmp::ULt => unreachable!("ULt is never produced by 128-bit comparisons"),
        };
        Ok(LoweredVal::Scalar {
            op: res,
            ty: ResolvedTy::Int(IntKind::Bool),
        })
    }

    fn cmp128_lt(
        &mut self,
        alo: MirOperand,
        ahi: MirOperand,
        blo: MirOperand,
        bhi: MirOperand,
        signed: bool,
    ) -> MirOperand {
        let hi_lt = if signed {
            self.compare(ahi.clone(), MirCmp::Lt, bhi.clone())
        } else {
            self.u64_lt(ahi.clone(), bhi.clone())
        };
        let hi_eq = self.compare(ahi, MirCmp::Eq, bhi);
        let lo_lt = self.u64_lt(alo, blo);
        let eq_and_lo = self.math(MirBinOp::BitAnd, hi_eq, lo_lt);
        self.math(MirBinOp::BitOr, hi_lt, eq_and_lo)
    }

    pub(super) fn lower_i128_arith(
        &mut self,
        op: BinOp,
        lv: LoweredVal,
        rv: LoweredVal,
    ) -> Result<LoweredVal, LowerError> {
        let ty = lv.ty();
        let signed = ty == ResolvedTy::I128;
        let (alo, ahi) = self.load_i128_words(&lv)?;
        if matches!(op, BinOp::Shl | BinOp::Shr) {
            let shift = match &rv {
                LoweredVal::Scalar { op: sop, .. } => sop.clone(),
                LoweredVal::AggregatePtr { .. } => self.load_i128_words(&rv)?.0,
                _ => return Err(err("shift count must be an integer")),
            };
            return self.lower_i128_shift(op == BinOp::Shl, signed, alo, ahi, shift, ty);
        }
        let (blo, bhi) = self.load_i128_words(&rv)?;
        match op {
            BinOp::Add | BinOp::AddWrap => {
                let (lo, hi, _, _) = self.add128_flags(alo, ahi, blo, bhi);
                self.make_i128(lo, hi, ty)
            }
            BinOp::Sub | BinOp::SubWrap => {
                let (lo, hi, _, _) = self.sub128_flags(alo, ahi, blo, bhi);
                self.make_i128(lo, hi, ty)
            }
            BinOp::Mul | BinOp::MulWrap => {
                let (lo, hi, _) = self.call_mul128(alo, ahi, blo, bhi, signed)?;
                self.make_i128(lo, hi, ty)
            }
            BinOp::Div | BinOp::Rem => {
                self.lower_i128_divrem(op == BinOp::Div, signed, alo, ahi, blo, bhi, ty)
            }
            BinOp::BitAnd => {
                let lo = self.math(MirBinOp::BitAnd, alo, blo);
                let hi = self.math(MirBinOp::BitAnd, ahi, bhi);
                self.make_i128(lo, hi, ty)
            }
            BinOp::BitOr => {
                let lo = self.math(MirBinOp::BitOr, alo, blo);
                let hi = self.math(MirBinOp::BitOr, ahi, bhi);
                self.make_i128(lo, hi, ty)
            }
            BinOp::BitXor => {
                let lo = self.math(MirBinOp::BitXor, alo, blo);
                let hi = self.math(MirBinOp::BitXor, ahi, bhi);
                self.make_i128(lo, hi, ty)
            }
            BinOp::AddChk | BinOp::SubChk | BinOp::MulChk => {
                let (lo, hi, ov) = match op {
                    BinOp::AddChk => {
                        let (lo, hi, u_ov, s_ov) = self.add128_flags(alo, ahi, blo, bhi);
                        (lo, hi, if signed { s_ov } else { u_ov })
                    }
                    BinOp::SubChk => {
                        let (lo, hi, u_ov, s_ov) = self.sub128_flags(alo, ahi, blo, bhi);
                        (lo, hi, if signed { s_ov } else { u_ov })
                    }
                    BinOp::MulChk => self.call_mul128(alo, ahi, blo, bhi, signed)?,
                    _ => unreachable!(),
                };
                let ok = self.compare(ov, MirCmp::Eq, C(0));
                self.tagged("Option", &ty, ok, |this| this.make_i128(lo, hi, ty.clone()))
            }
            BinOp::AddSat | BinOp::SubSat | BinOp::MulSat => {
                let (lo, hi, ov, sat_lo, sat_hi) = match op {
                    BinOp::AddSat => {
                        let (lo, hi, u_ov, s_ov) = self.add128_flags(alo, ahi.clone(), blo, bhi);
                        if signed {
                            let (slo, shi) = self.signed_sat_bound(ahi);
                            (lo, hi, s_ov, slo, shi)
                        } else {
                            (lo, hi, u_ov, C(-1), C(-1))
                        }
                    }
                    BinOp::SubSat => {
                        let (lo, hi, u_ov, s_ov) = self.sub128_flags(alo, ahi.clone(), blo, bhi);
                        if signed {
                            let (slo, shi) = self.signed_sat_bound(ahi);
                            (lo, hi, s_ov, slo, shi)
                        } else {
                            (lo, hi, u_ov, C(0), C(0))
                        }
                    }
                    BinOp::MulSat => {
                        let (lo, hi, ov) =
                            self.call_mul128(alo, ahi.clone(), blo, bhi.clone(), signed)?;
                        if signed {
                            let sign = self.math(MirBinOp::BitXor, ahi, bhi);
                            let (slo, shi) = self.signed_sat_bound(sign);
                            (lo, hi, ov, slo, shi)
                        } else {
                            (lo, hi, ov, C(-1), C(-1))
                        }
                    }
                    _ => unreachable!(),
                };
                let dst_lo = self.fresh_local("sat_lo", MirType::I64);
                let dst_hi = self.fresh_local("sat_hi", MirType::I64);
                let bb_sat = self.fresh_bb("sat_clamp");
                let bb_ok = self.fresh_bb("sat_ok");
                let bb_done = self.fresh_bb("sat_done");
                self.branch(ov, &bb_sat, &bb_ok);
                self.start_block(bb_sat);
                self.emit(MirStmt::Assign {
                    dst: dst_lo.clone(),
                    val: sat_lo,
                });
                self.emit(MirStmt::Assign {
                    dst: dst_hi.clone(),
                    val: sat_hi,
                });
                self.terminate(MirTerminator::Jump(bb_done.clone()));
                self.start_block(bb_ok);
                self.emit(MirStmt::Assign {
                    dst: dst_lo.clone(),
                    val: lo,
                });
                self.emit(MirStmt::Assign {
                    dst: dst_hi.clone(),
                    val: hi,
                });
                self.terminate(MirTerminator::Jump(bb_done.clone()));
                self.start_block(bb_done);
                self.make_i128(Local(dst_lo), Local(dst_hi), ty)
            }
            _ => Err(err(format!("unsupported 128-bit binary op `{op:?}`"))),
        }
    }

    /// Returns `i128::MAX` if `sign_word >= 0`, else `i128::MIN`.
    fn signed_sat_bound(&mut self, sign_word: MirOperand) -> (MirOperand, MirOperand) {
        let is_neg = self.compare(sign_word, MirCmp::Lt, C(0));
        let lo = self.fresh_local("sb_lo", MirType::I64);
        let hi = self.fresh_local("sb_hi", MirType::I64);
        let bb_neg = self.fresh_bb("sb_neg");
        let bb_pos = self.fresh_bb("sb_pos");
        let bb_done = self.fresh_bb("sb_done");
        self.branch(is_neg, &bb_neg, &bb_pos);
        self.start_block(bb_neg);
        self.emit(MirStmt::Assign {
            dst: lo.clone(),
            val: C(0),
        });
        self.emit(MirStmt::Assign {
            dst: hi.clone(),
            val: C(i64::MIN),
        });
        self.terminate(MirTerminator::Jump(bb_done.clone()));
        self.start_block(bb_pos);
        self.emit(MirStmt::Assign {
            dst: lo.clone(),
            val: C(-1),
        });
        self.emit(MirStmt::Assign {
            dst: hi.clone(),
            val: C(i64::MAX),
        });
        self.terminate(MirTerminator::Jump(bb_done.clone()));
        self.start_block(bb_done);
        (Local(lo), Local(hi))
    }

    fn lower_i128_shift(
        &mut self,
        left: bool,
        signed: bool,
        alo: MirOperand,
        ahi: MirOperand,
        shift: MirOperand,
        ty: ResolvedTy,
    ) -> Result<LoweredVal, LowerError> {
        let s = self.math(MirBinOp::BitAnd, shift, C(127));
        let out_lo = self.fresh_local("sh_lo", MirType::I64);
        let out_hi = self.fresh_local("sh_hi", MirType::I64);
        let bb_zero = self.fresh_bb("sh_zero");
        let bb_nz = self.fresh_bb("sh_nz");
        let bb_small = self.fresh_bb("sh_small");
        let bb_big = self.fresh_bb("sh_big");
        let bb_done = self.fresh_bb("sh_done");

        let is_zero = self.compare(s.clone(), MirCmp::Eq, C(0));
        self.branch(is_zero, &bb_zero, &bb_nz);

        self.start_block(bb_zero);
        self.emit(MirStmt::Assign {
            dst: out_lo.clone(),
            val: alo.clone(),
        });
        self.emit(MirStmt::Assign {
            dst: out_hi.clone(),
            val: ahi.clone(),
        });
        self.terminate(MirTerminator::Jump(bb_done.clone()));

        self.start_block(bb_nz);
        let is_small = self.compare(s.clone(), MirCmp::Lt, C(64));
        self.branch(is_small, &bb_small, &bb_big);

        self.start_block(bb_small);
        let inv = self.math(MirBinOp::Sub, C(64), s.clone());
        if left {
            let rlo = self.math(MirBinOp::Shl, alo.clone(), s.clone());
            let h1 = self.math(MirBinOp::Shl, ahi.clone(), s.clone());
            let h2 = self.math(MirBinOp::UShr, alo.clone(), inv);
            let rhi = self.math(MirBinOp::BitOr, h1, h2);
            self.emit(MirStmt::Assign {
                dst: out_lo.clone(),
                val: rlo,
            });
            self.emit(MirStmt::Assign {
                dst: out_hi.clone(),
                val: rhi,
            });
        } else {
            let l1 = self.math(MirBinOp::UShr, alo.clone(), s.clone());
            let l2 = self.math(MirBinOp::Shl, ahi.clone(), inv);
            let rlo = self.math(MirBinOp::BitOr, l1, l2);
            let hi_op = if signed {
                MirBinOp::Shr
            } else {
                MirBinOp::UShr
            };
            let rhi = self.math(hi_op, ahi.clone(), s.clone());
            self.emit(MirStmt::Assign {
                dst: out_lo.clone(),
                val: rlo,
            });
            self.emit(MirStmt::Assign {
                dst: out_hi.clone(),
                val: rhi,
            });
        }
        self.terminate(MirTerminator::Jump(bb_done.clone()));

        self.start_block(bb_big);
        let s2 = self.math(MirBinOp::Sub, s, C(64));
        if left {
            let rhi = self.math(MirBinOp::Shl, alo, s2);
            self.emit(MirStmt::Assign {
                dst: out_lo.clone(),
                val: C(0),
            });
            self.emit(MirStmt::Assign {
                dst: out_hi.clone(),
                val: rhi,
            });
        } else if signed {
            let rlo = self.math(MirBinOp::Shr, ahi.clone(), s2);
            let rhi = self.math(MirBinOp::Shr, ahi, C(63));
            self.emit(MirStmt::Assign {
                dst: out_lo.clone(),
                val: rlo,
            });
            self.emit(MirStmt::Assign {
                dst: out_hi.clone(),
                val: rhi,
            });
        } else {
            let rlo = self.math(MirBinOp::UShr, ahi, s2);
            self.emit(MirStmt::Assign {
                dst: out_lo.clone(),
                val: rlo,
            });
            self.emit(MirStmt::Assign {
                dst: out_hi.clone(),
                val: C(0),
            });
        }
        self.terminate(MirTerminator::Jump(bb_done.clone()));

        self.start_block(bb_done);
        self.make_i128(Local(out_lo), Local(out_hi), ty)
    }

    fn call_mul128(
        &mut self,
        alo: MirOperand,
        ahi: MirOperand,
        blo: MirOperand,
        bhi: MirOperand,
        signed: bool,
    ) -> Result<(MirOperand, MirOperand, MirOperand), LowerError> {
        self.ensure_u128_mul_helper();
        let callee = if signed {
            self.ensure_i128_mul_helper();
            MUL_I128_FN
        } else {
            MUL_U128_FN
        };
        let out_ptr = self.fresh_local("mul128_out", MirType::PtrI64);
        self.emit(MirStmt::StackAllocWords {
            dst: out_ptr.clone(),
            words: 2,
        });
        let ov = self.fresh_local("mul128_ov", MirType::I64);
        self.emit(MirStmt::Call {
            dst: Some(ov.clone()),
            callee: callee.into(),
            args: vec![
                (alo, MirType::I64),
                (ahi, MirType::I64),
                (blo, MirType::I64),
                (bhi, MirType::I64),
                (Local(out_ptr.clone()), MirType::PtrI64),
            ],
        });
        let lo = self.word(&out_ptr, 0);
        let hi = self.word(&out_ptr, 1);
        Ok((lo, hi, Local(ov)))
    }

    #[allow(clippy::too_many_arguments)]
    fn lower_i128_divrem(
        &mut self,
        is_div: bool,
        signed: bool,
        alo: MirOperand,
        ahi: MirOperand,
        blo: MirOperand,
        bhi: MirOperand,
        ty: ResolvedTy,
    ) -> Result<LoweredVal, LowerError> {
        self.ensure_u128_divmod_helper();
        let out4 = self.fresh_local("dm128_out", MirType::PtrI64);
        self.emit(MirStmt::StackAllocWords {
            dst: out4.clone(),
            words: 4,
        });
        if !signed {
            self.emit(MirStmt::Call {
                dst: None,
                callee: DIVMOD_U128_FN.into(),
                args: vec![
                    (alo, MirType::I64),
                    (ahi, MirType::I64),
                    (blo, MirType::I64),
                    (bhi, MirType::I64),
                    (Local(out4.clone()), MirType::PtrI64),
                ],
            });
            let off = if is_div { 0 } else { 2 };
            let rlo = self.word(&out4, off);
            let rhi = self.word(&out4, off + 1);
            return self.make_i128(rlo, rhi, ty);
        }
        let neg_a = self.compare(ahi.clone(), MirCmp::Lt, C(0));
        let neg_b = self.compare(bhi.clone(), MirCmp::Lt, C(0));
        let (ualo, uahi) = self.cond_neg128(neg_a.clone(), alo, ahi);
        let (ublo, ubhi) = self.cond_neg128(neg_b.clone(), blo, bhi);
        self.emit(MirStmt::Call {
            dst: None,
            callee: DIVMOD_U128_FN.into(),
            args: vec![
                (ualo, MirType::I64),
                (uahi, MirType::I64),
                (ublo, MirType::I64),
                (ubhi, MirType::I64),
                (Local(out4.clone()), MirType::PtrI64),
            ],
        });
        let off = if is_div { 0 } else { 2 };
        let rlo = self.word(&out4, off);
        let rhi = self.word(&out4, off + 1);
        let flip = if is_div {
            self.math(MirBinOp::BitXor, neg_a, neg_b)
        } else {
            neg_a
        };
        let (flo, fhi) = self.cond_neg128(flip, rlo, rhi);
        self.make_i128(flo, fhi, ty)
    }

    fn cond_neg128(
        &mut self,
        cond: MirOperand,
        lo: MirOperand,
        hi: MirOperand,
    ) -> (MirOperand, MirOperand) {
        let out_lo = self.fresh_local("cn_lo", MirType::I64);
        let out_hi = self.fresh_local("cn_hi", MirType::I64);
        let bb_neg = self.fresh_bb("cn_neg");
        let bb_keep = self.fresh_bb("cn_keep");
        let bb_done = self.fresh_bb("cn_done");
        self.branch(cond, &bb_neg, &bb_keep);
        self.start_block(bb_neg);
        let (nlo, nhi, _, _) = self.sub128_flags(C(0), C(0), lo.clone(), hi.clone());
        self.emit(MirStmt::Assign {
            dst: out_lo.clone(),
            val: nlo,
        });
        self.emit(MirStmt::Assign {
            dst: out_hi.clone(),
            val: nhi,
        });
        self.terminate(MirTerminator::Jump(bb_done.clone()));
        self.start_block(bb_keep);
        self.emit(MirStmt::Assign {
            dst: out_lo.clone(),
            val: lo,
        });
        self.emit(MirStmt::Assign {
            dst: out_hi.clone(),
            val: hi,
        });
        self.terminate(MirTerminator::Jump(bb_done.clone()));
        self.start_block(bb_done);
        (Local(out_lo), Local(out_hi))
    }

    pub(super) fn lower_i128_cast(
        &mut self,
        val: LoweredVal,
        dst_ty: ResolvedTy,
    ) -> Result<LoweredVal, LowerError> {
        let src_ty = val.ty();
        // 1. 128-bit -> 128-bit
        if src_ty.is_int128() && dst_ty.is_int128() {
            let (lo, hi) = self.load_i128_words(&val)?;
            return self.make_i128(lo, hi, dst_ty);
        }
        // 2. scalar int -> 128-bit
        if let (
            LoweredVal::Scalar {
                op,
                ty: ResolvedTy::Int(k),
            },
            true,
        ) = (&val, dst_ty.is_int128())
        {
            let hi = if k.is_signed() {
                self.math(MirBinOp::Shr, op.clone(), C(63))
            } else {
                C(0)
            };
            return self.make_i128(op.clone(), hi, dst_ty);
        }
        // 3. f32 / f64 -> 128-bit
        if matches!(src_ty, ResolvedTy::F32 | ResolvedTy::F64) && dst_ty.is_int128() {
            let LoweredVal::Scalar { op, .. } = val else {
                return Err(err("expected float scalar"));
            };
            let f64_op = if src_ty == ResolvedTy::F32 {
                let d = self.fresh_local("f32_to_f64", MirType::F64);
                self.emit(MirStmt::F32ToF64 {
                    dst: d.clone(),
                    val: op,
                });
                Local(d)
            } else {
                op
            };
            self.ensure_f64_to_128_helper();
            let out_ptr = self.alloc_aggregate("f2i128", &dst_ty)?;
            self.emit(MirStmt::Call {
                dst: None,
                callee: F64_TO_128_FN.into(),
                args: vec![
                    (f64_op, MirType::F64),
                    (C(i64::from(dst_ty == ResolvedTy::I128)), MirType::I64),
                    (Local(out_ptr.clone()), MirType::PtrI64),
                ],
            });
            return Ok(LoweredVal::AggregatePtr {
                ptr_local: out_ptr,
                ty: dst_ty,
            });
        }
        // 4. 128-bit -> scalar int
        if src_ty.is_int128()
            && let ResolvedTy::Int(dst_k) = dst_ty
        {
            let (lo, _) = self.load_i128_words(&val)?;
            let out = if let Some(mask) = dst_k.wrap_mask() {
                self.math(MirBinOp::BitAnd, lo, C(mask))
            } else if dst_k.is_signed() && dst_k.bit_width() < 64 {
                let shift = C(i64::from(64 - dst_k.bit_width()));
                let lifted = self.math(MirBinOp::Shl, lo, shift.clone());
                self.math(MirBinOp::Shr, lifted, shift)
            } else {
                lo
            };
            return Ok(LoweredVal::Scalar {
                op: out,
                ty: dst_ty,
            });
        }
        // 5. 128-bit -> f64 / f32
        if src_ty.is_int128() && matches!(dst_ty, ResolvedTy::F64 | ResolvedTy::F32) {
            let (lo, hi) = self.load_i128_words(&val)?;
            let f_hi = self.fresh_local("i128_fhi", MirType::F64);
            if src_ty == ResolvedTy::I128 {
                self.emit(MirStmt::IntToF64 {
                    dst: f_hi.clone(),
                    val: hi,
                });
            } else {
                self.emit(MirStmt::UIntToF64 {
                    dst: f_hi.clone(),
                    val: hi,
                });
            }
            let scaled = self.fresh_local("i128_fsc", MirType::F64);
            self.emit(MirStmt::FBinOp {
                dst: scaled.clone(),
                op: MirBinOp::Mul,
                lhs: Local(f_hi),
                rhs: MirOperand::f64_const(18446744073709551616.0),
            });
            let f_lo = self.fresh_local("i128_flo", MirType::F64);
            self.emit(MirStmt::UIntToF64 {
                dst: f_lo.clone(),
                val: lo,
            });
            let sum = self.fresh_local("i128_f64", MirType::F64);
            self.emit(MirStmt::FBinOp {
                dst: sum.clone(),
                op: MirBinOp::Add,
                lhs: Local(scaled),
                rhs: Local(f_lo),
            });
            if dst_ty == ResolvedTy::F32 {
                let f32_v = self.fresh_local("i128_f32", MirType::F32);
                self.emit(MirStmt::F64ToF32 {
                    dst: f32_v.clone(),
                    val: Local(sum),
                });
                return Ok(LoweredVal::Scalar {
                    op: Local(f32_v),
                    ty: ResolvedTy::F32,
                });
            }
            return Ok(LoweredVal::Scalar {
                op: Local(sum),
                ty: ResolvedTy::F64,
            });
        }
        Err(err(format!(
            "unsupported cast from {src_ty:?} to {dst_ty:?}"
        )))
    }

    pub(super) fn lower_i128_println(&mut self, val: LoweredVal) -> Result<(), LowerError> {
        let signed = val.ty() == ResolvedTy::I128;
        let (lo, hi) = self.load_i128_words(&val)?;
        self.ensure_i128_print_helper();
        self.emit(MirStmt::Call {
            dst: None,
            callee: PRINT_128_FN.into(),
            args: vec![
                (lo, MirType::I64),
                (hi, MirType::I64),
                (C(i64::from(signed)), MirType::I64),
            ],
        });
        Ok(())
    }

    /// Lowers `leading_zeros`, `trailing_zeros`, `count_ones`, `swap_bytes`, `rotate_left`,
    /// `rotate_right` on `i128` / `u128` operands.
    pub(super) fn lower_i128_bit_intrinsic(
        &mut self,
        name: &str,
        val: LoweredVal,
        shift: Option<MirOperand>,
    ) -> Result<LoweredVal, LowerError> {
        let ty = val.ty();
        let (lo, hi) = self.load_i128_words(&val)?;
        let emit_un = |this: &mut Self, uop: MirBitUnOp, v: MirOperand| -> MirOperand {
            let dst = this.fresh_local("bit128", MirType::I64);
            this.emit(MirStmt::BitUnOp {
                dst: dst.clone(),
                op: uop,
                val: v,
            });
            Local(dst)
        };
        match name {
            "leading_zeros" => {
                let dst = self.fresh_local("clz128", MirType::I64);
                let bb_hi = self.fresh_bb("clz_hi");
                let bb_lo = self.fresh_bb("clz_lo");
                let bb_done = self.fresh_bb("clz_done");
                let hi_nz = self.compare(hi.clone(), MirCmp::Ne, C(0));
                self.branch(hi_nz, &bb_hi, &bb_lo);
                self.start_block(bb_hi);
                let c_hi = emit_un(self, MirBitUnOp::Clz, hi);
                self.emit(MirStmt::Assign {
                    dst: dst.clone(),
                    val: c_hi,
                });
                self.terminate(MirTerminator::Jump(bb_done.clone()));
                self.start_block(bb_lo);
                let c_lo = emit_un(self, MirBitUnOp::Clz, lo);
                let sum = self.math(MirBinOp::Add, c_lo, C(64));
                self.emit(MirStmt::Assign {
                    dst: dst.clone(),
                    val: sum,
                });
                self.terminate(MirTerminator::Jump(bb_done.clone()));
                self.start_block(bb_done);
                Ok(LoweredVal::Scalar {
                    op: Local(dst),
                    ty: ResolvedTy::Int(IntKind::I64),
                })
            }
            "trailing_zeros" => {
                let dst = self.fresh_local("ctz128", MirType::I64);
                let bb_lo = self.fresh_bb("ctz_lo");
                let bb_hi = self.fresh_bb("ctz_hi");
                let bb_done = self.fresh_bb("ctz_done");
                let lo_nz = self.compare(lo.clone(), MirCmp::Ne, C(0));
                self.branch(lo_nz, &bb_lo, &bb_hi);
                self.start_block(bb_lo);
                let c_lo = emit_un(self, MirBitUnOp::Ctz, lo);
                self.emit(MirStmt::Assign {
                    dst: dst.clone(),
                    val: c_lo,
                });
                self.terminate(MirTerminator::Jump(bb_done.clone()));
                self.start_block(bb_hi);
                let c_hi = emit_un(self, MirBitUnOp::Ctz, hi);
                let sum = self.math(MirBinOp::Add, c_hi, C(64));
                self.emit(MirStmt::Assign {
                    dst: dst.clone(),
                    val: sum,
                });
                self.terminate(MirTerminator::Jump(bb_done.clone()));
                self.start_block(bb_done);
                Ok(LoweredVal::Scalar {
                    op: Local(dst),
                    ty: ResolvedTy::Int(IntKind::I64),
                })
            }
            "count_ones" => {
                let c1 = emit_un(self, MirBitUnOp::Popcnt, lo);
                let c2 = emit_un(self, MirBitUnOp::Popcnt, hi);
                let sum = self.math(MirBinOp::Add, c1, c2);
                Ok(LoweredVal::Scalar {
                    op: sum,
                    ty: ResolvedTy::Int(IntKind::I64),
                })
            }
            "swap_bytes" => {
                let new_lo = emit_un(self, MirBitUnOp::Bswap, hi);
                let new_hi = emit_un(self, MirBitUnOp::Bswap, lo);
                self.make_i128(new_lo, new_hi, ty)
            }
            "rotate_left" | "rotate_right" => {
                let Some(sh) = shift else {
                    return Err(err(format!("`{name}` requires a rotation count")));
                };
                let k = self.math(MirBinOp::BitAnd, sh, C(127));
                let r = if name == "rotate_right" {
                    let sub = self.math(MirBinOp::Sub, C(128), k);
                    self.math(MirBinOp::BitAnd, sub, C(127))
                } else {
                    k
                };
                let out_lo = self.fresh_local("rot_lo", MirType::I64);
                let out_hi = self.fresh_local("rot_hi", MirType::I64);
                let bb_z = self.fresh_bb("rot_z");
                let bb_nz = self.fresh_bb("rot_nz");
                let bb_64 = self.fresh_bb("rot_64");
                let bb_n64 = self.fresh_bb("rot_n64");
                let bb_lt64 = self.fresh_bb("rot_lt64");
                let bb_gt64 = self.fresh_bb("rot_gt64");
                let bb_done = self.fresh_bb("rot_done");

                let is_z = self.compare(r.clone(), MirCmp::Eq, C(0));
                self.branch(is_z, &bb_z, &bb_nz);

                self.start_block(bb_z);
                self.emit(MirStmt::Assign {
                    dst: out_lo.clone(),
                    val: lo.clone(),
                });
                self.emit(MirStmt::Assign {
                    dst: out_hi.clone(),
                    val: hi.clone(),
                });
                self.terminate(MirTerminator::Jump(bb_done.clone()));

                self.start_block(bb_nz);
                let is_64 = self.compare(r.clone(), MirCmp::Eq, C(64));
                self.branch(is_64, &bb_64, &bb_n64);

                self.start_block(bb_64);
                self.emit(MirStmt::Assign {
                    dst: out_lo.clone(),
                    val: hi.clone(),
                });
                self.emit(MirStmt::Assign {
                    dst: out_hi.clone(),
                    val: lo.clone(),
                });
                self.terminate(MirTerminator::Jump(bb_done.clone()));

                self.start_block(bb_n64);
                let is_lt = self.compare(r.clone(), MirCmp::Lt, C(64));
                self.branch(is_lt, &bb_lt64, &bb_gt64);

                self.start_block(bb_lt64);
                let inv = self.math(MirBinOp::Sub, C(64), r.clone());
                let nl1 = self.math(MirBinOp::Shl, lo.clone(), r.clone());
                let nl2 = self.math(MirBinOp::UShr, hi.clone(), inv.clone());
                let nl = self.math(MirBinOp::BitOr, nl1, nl2);
                let nh1 = self.math(MirBinOp::Shl, hi.clone(), r.clone());
                let nh2 = self.math(MirBinOp::UShr, lo.clone(), inv);
                let nh = self.math(MirBinOp::BitOr, nh1, nh2);
                self.emit(MirStmt::Assign {
                    dst: out_lo.clone(),
                    val: nl,
                });
                self.emit(MirStmt::Assign {
                    dst: out_hi.clone(),
                    val: nh,
                });
                self.terminate(MirTerminator::Jump(bb_done.clone()));

                self.start_block(bb_gt64);
                let s = self.math(MirBinOp::Sub, r, C(64));
                let inv2 = self.math(MirBinOp::Sub, C(64), s.clone());
                let gl1 = self.math(MirBinOp::Shl, hi.clone(), s.clone());
                let gl2 = self.math(MirBinOp::UShr, lo.clone(), inv2.clone());
                let gl = self.math(MirBinOp::BitOr, gl1, gl2);
                let gh1 = self.math(MirBinOp::Shl, lo, s);
                let gh2 = self.math(MirBinOp::UShr, hi, inv2);
                let gh = self.math(MirBinOp::BitOr, gh1, gh2);
                self.emit(MirStmt::Assign {
                    dst: out_lo.clone(),
                    val: gl,
                });
                self.emit(MirStmt::Assign {
                    dst: out_hi.clone(),
                    val: gh,
                });
                self.terminate(MirTerminator::Jump(bb_done.clone()));

                self.start_block(bb_done);
                self.make_i128(Local(out_lo), Local(out_hi), ty)
            }
            _ => Err(err(format!("unknown bit intrinsic `{name}`"))),
        }
    }

    fn ensure_u128_mul_helper(&mut self) {
        if self.index.helper_fns.contains_key(MUL_U128_FN) {
            return;
        }
        self.index
            .helper_fns
            .insert(MUL_U128_FN.into(), build_u128_mul_helper());
    }

    fn ensure_i128_mul_helper(&mut self) {
        self.ensure_u128_mul_helper();
        if self.index.helper_fns.contains_key(MUL_I128_FN) {
            return;
        }
        self.index
            .helper_fns
            .insert(MUL_I128_FN.into(), build_i128_mul_helper());
    }

    fn ensure_u128_divmod_helper(&mut self) {
        if self.index.helper_fns.contains_key(DIVMOD_U128_FN) {
            return;
        }
        self.index
            .helper_fns
            .insert(DIVMOD_U128_FN.into(), build_u128_divmod_helper());
    }

    fn ensure_f64_to_128_helper(&mut self) {
        if self.index.helper_fns.contains_key(F64_TO_128_FN) {
            return;
        }
        self.index
            .helper_fns
            .insert(F64_TO_128_FN.into(), build_f64_to_128_helper());
    }

    fn ensure_i128_print_helper(&mut self) {
        self.ensure_u128_divmod_helper();
        if self.index.helper_fns.contains_key(PRINT_128_FN) {
            return;
        }
        self.index
            .helper_fns
            .insert(PRINT_128_FN.into(), build_i128_print_helper());
    }
}

struct MirBuilder {
    locals: BTreeMap<String, MirType>,
    blocks: Vec<MirBlock>,
    cur_label: String,
    cur_stmts: Vec<MirStmt>,
    terminated: bool,
    tmp_id: usize,
    bb_id: usize,
}

impl MirBuilder {
    fn new() -> Self {
        Self {
            locals: BTreeMap::new(),
            blocks: Vec::new(),
            cur_label: "entry".into(),
            cur_stmts: Vec::new(),
            terminated: false,
            tmp_id: 0,
            bb_id: 0,
        }
    }

    fn local(&mut self, prefix: &str, ty: MirType) -> String {
        let n = format!("{prefix}_{}", self.tmp_id);
        self.tmp_id += 1;
        self.locals.insert(n.clone(), ty);
        n
    }

    fn bb(&mut self, prefix: &str) -> String {
        let n = format!("{prefix}_{}", self.bb_id);
        self.bb_id += 1;
        n
    }

    fn emit(&mut self, stmt: MirStmt) {
        if !self.terminated {
            self.cur_stmts.push(stmt);
        }
    }

    fn term(&mut self, term: MirTerminator) {
        if !self.terminated {
            let stmts = std::mem::take(&mut self.cur_stmts);
            let label = std::mem::take(&mut self.cur_label);
            self.blocks.push(MirBlock { label, stmts, term });
            self.terminated = true;
        }
    }

    fn start(&mut self, label: String) {
        if !self.terminated {
            self.term(MirTerminator::Jump(label.clone()));
        }
        self.cur_label = label;
        self.cur_stmts.clear();
        self.terminated = false;
    }

    fn math(&mut self, op: MirBinOp, lhs: MirOperand, rhs: MirOperand) -> MirOperand {
        let dst = self.local("m", MirType::I64);
        self.emit(MirStmt::BinOp {
            dst: dst.clone(),
            op,
            lhs,
            rhs,
            nsw: false,
        });
        Local(dst)
    }

    fn cmp(&mut self, lhs: MirOperand, cmp: MirCmp, rhs: MirOperand) -> MirOperand {
        let dst = self.local("c", MirType::I64);
        self.emit(MirStmt::Cmp {
            dst: dst.clone(),
            lhs,
            cmp,
            rhs,
        });
        Local(dst)
    }

    fn u64_lt(&mut self, a: MirOperand, b: MirOperand) -> MirOperand {
        let la = self.math(MirBinOp::BitXor, a, C(i64::MIN));
        let lb = self.math(MirBinOp::BitXor, b, C(i64::MIN));
        self.cmp(la, MirCmp::Lt, lb)
    }

    fn branch(&mut self, cond: MirOperand, yes: &str, no: &str) {
        self.term(MirTerminator::BranchCmp {
            lhs: cond,
            cmp: MirCmp::Ne,
            rhs: C(0),
            then_bb: yes.into(),
            else_bb: no.into(),
        });
    }

    fn sub128(
        &mut self,
        alo: MirOperand,
        ahi: MirOperand,
        blo: MirOperand,
        bhi: MirOperand,
    ) -> (MirOperand, MirOperand) {
        let borrow = self.u64_lt(alo.clone(), blo.clone());
        let lo = self.math(MirBinOp::Sub, alo, blo);
        let hi1 = self.math(MirBinOp::Sub, ahi, bhi);
        let hi = self.math(MirBinOp::Sub, hi1, borrow);
        (lo, hi)
    }

    fn mul_u64_wide(&mut self, x: MirOperand, y: MirOperand) -> (MirOperand, MirOperand) {
        let mask = C(0xFFFF_FFFF);
        let xl = self.math(MirBinOp::BitAnd, x.clone(), mask.clone());
        let xh = self.math(MirBinOp::UShr, x, C(32));
        let yl = self.math(MirBinOp::BitAnd, y.clone(), mask.clone());
        let yh = self.math(MirBinOp::UShr, y, C(32));
        let p0 = self.math(MirBinOp::Mul, xl.clone(), yl.clone());
        let p1 = self.math(MirBinOp::Mul, xl, yh.clone());
        let p2 = self.math(MirBinOp::Mul, xh.clone(), yl);
        let p3 = self.math(MirBinOp::Mul, xh, yh);
        let p0_hi = self.math(MirBinOp::UShr, p0.clone(), C(32));
        let p1_lo = self.math(MirBinOp::BitAnd, p1.clone(), mask.clone());
        let p2_lo = self.math(MirBinOp::BitAnd, p2.clone(), mask.clone());
        let mid1 = self.math(MirBinOp::Add, p0_hi, p1_lo);
        let mid = self.math(MirBinOp::Add, mid1, p2_lo);
        let p0_lo = self.math(MirBinOp::BitAnd, p0, mask);
        let mid_sh = self.math(MirBinOp::Shl, mid.clone(), C(32));
        let lo = self.math(MirBinOp::BitOr, p0_lo, mid_sh);
        let p1_hi = self.math(MirBinOp::UShr, p1, C(32));
        let p2_hi = self.math(MirBinOp::UShr, p2, C(32));
        let mid_hi = self.math(MirBinOp::UShr, mid, C(32));
        let h1 = self.math(MirBinOp::Add, p3, p1_hi);
        let h2 = self.math(MirBinOp::Add, h1, p2_hi);
        let hi = self.math(MirBinOp::Add, h2, mid_hi);
        (lo, hi)
    }

    fn finish(self, name: &str, params: Vec<MirParam>, ret_ty: MirType) -> MirFn {
        MirFn {
            name: name.into(),
            export_name: name.into(),
            params,
            ret_ty,
            locals: self.locals,
            blocks: self.blocks,
            proven_verified: false,
            exported: false,
        }
    }
}

fn param(name: &str, ty: MirType) -> MirParam {
    MirParam {
        name: name.into(),
        ty,
        readonly: ty != MirType::PtrI64,
        noalias: NoAliasJustification::None,
    }
}

fn build_u128_mul_helper() -> MirFn {
    let mut b = MirBuilder::new();
    let (alo, ahi, blo, bhi) = (
        Local("a_lo".into()),
        Local("a_hi".into()),
        Local("b_lo".into()),
        Local("b_hi".into()),
    );
    let (p_lo, p_hi) = b.mul_u64_wide(alo.clone(), blo.clone());
    let (c1_lo, c1_hi) = b.mul_u64_wide(ahi.clone(), blo);
    let (c2_lo, c2_hi) = b.mul_u64_wide(alo, bhi.clone());
    let s1 = b.math(MirBinOp::Add, p_hi.clone(), c1_lo);
    let ov1 = b.u64_lt(s1.clone(), p_hi);
    let res_hi = b.math(MirBinOp::Add, s1.clone(), c2_lo);
    let ov2 = b.u64_lt(res_hi.clone(), s1);
    let ahi_nz = b.cmp(ahi, MirCmp::Ne, C(0));
    let bhi_nz = b.cmp(bhi, MirCmp::Ne, C(0));
    let ov_cross = b.math(MirBinOp::BitAnd, ahi_nz, bhi_nz);
    let ov_c1 = b.cmp(c1_hi, MirCmp::Ne, C(0));
    let ov_c2 = b.cmp(c2_hi, MirCmp::Ne, C(0));
    let mut ov = b.math(MirBinOp::BitOr, ov_cross, ov_c1);
    ov = b.math(MirBinOp::BitOr, ov, ov_c2);
    ov = b.math(MirBinOp::BitOr, ov, ov1);
    ov = b.math(MirBinOp::BitOr, ov, ov2);
    b.emit(MirStmt::StoreI64 {
        base: "out".into(),
        idx: C(0),
        val: p_lo,
        bounds_proven: true,
    });
    b.emit(MirStmt::StoreI64 {
        base: "out".into(),
        idx: C(1),
        val: res_hi,
        bounds_proven: true,
    });
    b.term(MirTerminator::ReturnVal(ov));
    b.finish(
        MUL_U128_FN,
        vec![
            param("a_lo", MirType::I64),
            param("a_hi", MirType::I64),
            param("b_lo", MirType::I64),
            param("b_hi", MirType::I64),
            param("out", MirType::PtrI64),
        ],
        MirType::I64,
    )
}

fn build_i128_mul_helper() -> MirFn {
    let mut b = MirBuilder::new();
    let (alo, ahi, blo, bhi) = (
        Local("a_lo".into()),
        Local("a_hi".into()),
        Local("b_lo".into()),
        Local("b_hi".into()),
    );
    let neg_a = b.cmp(ahi.clone(), MirCmp::Lt, C(0));
    let neg_b = b.cmp(bhi.clone(), MirCmp::Lt, C(0));
    let neg_res = b.math(MirBinOp::BitXor, neg_a.clone(), neg_b.clone());

    let ualo = b.local("ualo", MirType::I64);
    let uahi = b.local("uahi", MirType::I64);
    let bb_na = b.bb("na");
    let bb_pa = b.bb("pa");
    let bb_da = b.bb("da");
    b.branch(neg_a, &bb_na, &bb_pa);
    b.start(bb_na);
    let (nalo, nahi) = b.sub128(C(0), C(0), alo.clone(), ahi.clone());
    b.emit(MirStmt::Assign {
        dst: ualo.clone(),
        val: nalo,
    });
    b.emit(MirStmt::Assign {
        dst: uahi.clone(),
        val: nahi,
    });
    b.term(MirTerminator::Jump(bb_da.clone()));
    b.start(bb_pa);
    b.emit(MirStmt::Assign {
        dst: ualo.clone(),
        val: alo,
    });
    b.emit(MirStmt::Assign {
        dst: uahi.clone(),
        val: ahi,
    });
    b.term(MirTerminator::Jump(bb_da.clone()));
    b.start(bb_da);

    let ublo = b.local("ublo", MirType::I64);
    let ubhi = b.local("ubhi", MirType::I64);
    let bb_nb = b.bb("nb");
    let bb_pb = b.bb("pb");
    let bb_db = b.bb("db");
    b.branch(neg_b, &bb_nb, &bb_pb);
    b.start(bb_nb);
    let (nblo, nbhi) = b.sub128(C(0), C(0), blo.clone(), bhi.clone());
    b.emit(MirStmt::Assign {
        dst: ublo.clone(),
        val: nblo,
    });
    b.emit(MirStmt::Assign {
        dst: ubhi.clone(),
        val: nbhi,
    });
    b.term(MirTerminator::Jump(bb_db.clone()));
    b.start(bb_pb);
    b.emit(MirStmt::Assign {
        dst: ublo.clone(),
        val: blo,
    });
    b.emit(MirStmt::Assign {
        dst: ubhi.clone(),
        val: bhi,
    });
    b.term(MirTerminator::Jump(bb_db.clone()));
    b.start(bb_db);

    let u_ov = b.local("uov", MirType::I64);
    b.emit(MirStmt::Call {
        dst: Some(u_ov.clone()),
        callee: MUL_U128_FN.into(),
        args: vec![
            (Local(ualo), MirType::I64),
            (Local(uahi), MirType::I64),
            (Local(ublo), MirType::I64),
            (Local(ubhi), MirType::I64),
            (Local("out".into()), MirType::PtrI64),
        ],
    });
    let mag_lo = b.local("mlo", MirType::I64);
    let mag_hi = b.local("mhi", MirType::I64);
    b.emit(MirStmt::LoadI64 {
        dst: mag_lo.clone(),
        base: "out".into(),
        idx: C(0),
        bounds_proven: true,
    });
    b.emit(MirStmt::LoadI64 {
        dst: mag_hi.clone(),
        base: "out".into(),
        idx: C(1),
        bounds_proven: true,
    });

    let s_ov = b.local("sov", MirType::I64);
    let bb_nr = b.bb("nr");
    let bb_pr = b.bb("pr");
    let bb_dr = b.bb("dr");
    b.branch(neg_res, &bb_nr, &bb_pr);

    b.start(bb_nr);
    // Negative result valid iff u_ov == 0 && (mag_hi >= 0 || (mag_hi == i64::MIN && mag_lo == 0)).
    let pos_ok = b.cmp(Local(mag_hi.clone()), MirCmp::Ge, C(0));
    let min_hi = b.cmp(Local(mag_hi.clone()), MirCmp::Eq, C(i64::MIN));
    let min_lo = b.cmp(Local(mag_lo.clone()), MirCmp::Eq, C(0));
    let exact_min = b.math(MirBinOp::BitAnd, min_hi, min_lo);
    let fit = b.math(MirBinOp::BitOr, pos_ok, exact_min);
    let bad_mag = b.cmp(fit, MirCmp::Eq, C(0));
    let ov_n = b.math(MirBinOp::BitOr, Local(u_ov.clone()), bad_mag);
    b.emit(MirStmt::Assign {
        dst: s_ov.clone(),
        val: ov_n,
    });
    let (rlo, rhi) = b.sub128(C(0), C(0), Local(mag_lo), Local(mag_hi.clone()));
    b.emit(MirStmt::StoreI64 {
        base: "out".into(),
        idx: C(0),
        val: rlo,
        bounds_proven: true,
    });
    b.emit(MirStmt::StoreI64 {
        base: "out".into(),
        idx: C(1),
        val: rhi,
        bounds_proven: true,
    });
    b.term(MirTerminator::Jump(bb_dr.clone()));

    b.start(bb_pr);
    let too_big = b.cmp(Local(mag_hi), MirCmp::Lt, C(0));
    let ov_p = b.math(MirBinOp::BitOr, Local(u_ov), too_big);
    b.emit(MirStmt::Assign {
        dst: s_ov.clone(),
        val: ov_p,
    });
    b.term(MirTerminator::Jump(bb_dr.clone()));

    b.start(bb_dr);
    b.term(MirTerminator::ReturnVal(Local(s_ov)));
    b.finish(
        MUL_I128_FN,
        vec![
            param("a_lo", MirType::I64),
            param("a_hi", MirType::I64),
            param("b_lo", MirType::I64),
            param("b_hi", MirType::I64),
            param("out", MirType::PtrI64),
        ],
        MirType::I64,
    )
}

fn build_u128_divmod_helper() -> MirFn {
    let mut b = MirBuilder::new();
    let (alo, ahi, blo, bhi) = (
        Local("a_lo".into()),
        Local("a_hi".into()),
        Local("b_lo".into()),
        Local("b_hi".into()),
    );
    let b_or = b.math(MirBinOp::BitOr, blo.clone(), bhi.clone());
    let is_zero = b.cmp(b_or, MirCmp::Eq, C(0));
    let bb_trap = b.bb("div0");
    let bb_init = b.bb("init");
    b.branch(is_zero, &bb_trap, &bb_init);

    b.start(bb_trap);
    b.emit(MirStmt::Trap { code: 100 });
    b.term(MirTerminator::Return);

    b.start(bb_init);
    let q_lo = b.local("qlo", MirType::I64);
    let q_hi = b.local("qhi", MirType::I64);
    let r_lo = b.local("rlo", MirType::I64);
    let r_hi = b.local("rhi", MirType::I64);
    let idx = b.local("idx", MirType::I64);

    let bb_fast = b.bb("fast64");
    let bb_slow = b.bb("slow128");
    let bb_hdr = b.bb("hdr");
    let bb_body = b.bb("body");
    let bb_done = b.bb("done");
    let hi_or = b.math(MirBinOp::BitOr, ahi.clone(), bhi.clone());
    let both_64 = b.cmp(hi_or, MirCmp::Eq, C(0));
    b.branch(both_64, &bb_fast, &bb_slow);

    b.start(bb_fast);
    let fq = b.math(MirBinOp::UDiv, alo.clone(), blo.clone());
    let fr = b.math(MirBinOp::URem, alo.clone(), blo.clone());
    b.emit(MirStmt::Assign {
        dst: q_lo.clone(),
        val: fq,
    });
    b.emit(MirStmt::Assign {
        dst: r_lo.clone(),
        val: fr,
    });
    b.term(MirTerminator::Jump(bb_done.clone()));

    b.start(bb_slow);
    b.emit(MirStmt::Assign {
        dst: idx.clone(),
        val: C(127),
    });
    b.term(MirTerminator::Jump(bb_hdr.clone()));

    b.start(bb_hdr.clone());
    let cont = b.cmp(Local(idx.clone()), MirCmp::Ge, C(0));
    b.branch(cont, &bb_body, &bb_done);

    b.start(bb_body);
    let bit = b.local("bit", MirType::I64);
    let bb_bhi = b.bb("bhi");
    let bb_blo = b.bb("blo");
    let bb_bjoin = b.bb("bjoin");
    let ge64 = b.cmp(Local(idx.clone()), MirCmp::Ge, C(64));
    b.branch(ge64.clone(), &bb_bhi, &bb_blo);

    b.start(bb_bhi);
    let sh_hi = b.math(MirBinOp::Sub, Local(idx.clone()), C(64));
    let shifted_a = b.math(MirBinOp::UShr, ahi, sh_hi);
    let masked_a = b.math(MirBinOp::BitAnd, shifted_a, C(1));
    b.emit(MirStmt::Assign {
        dst: bit.clone(),
        val: masked_a,
    });
    b.term(MirTerminator::Jump(bb_bjoin.clone()));

    b.start(bb_blo);
    let shifted_al = b.math(MirBinOp::UShr, alo, Local(idx.clone()));
    let masked_al = b.math(MirBinOp::BitAnd, shifted_al, C(1));
    b.emit(MirStmt::Assign {
        dst: bit.clone(),
        val: masked_al,
    });
    b.term(MirTerminator::Jump(bb_bjoin.clone()));

    b.start(bb_bjoin);
    let r_carry = b.math(MirBinOp::UShr, Local(r_hi.clone()), C(63));
    let rhi_sh = b.math(MirBinOp::Shl, Local(r_hi.clone()), C(1));
    let rlo_top = b.math(MirBinOp::UShr, Local(r_lo.clone()), C(63));
    let next_rhi = b.math(MirBinOp::BitOr, rhi_sh, rlo_top);
    let rlo_sh = b.math(MirBinOp::Shl, Local(r_lo.clone()), C(1));
    let next_rlo = b.math(MirBinOp::BitOr, rlo_sh, Local(bit));
    b.emit(MirStmt::Assign {
        dst: r_lo.clone(),
        val: next_rlo,
    });
    b.emit(MirStmt::Assign {
        dst: r_hi.clone(),
        val: next_rhi,
    });

    // Compare r >= b (unsigned 128-bit) || r_carry != 0
    let hi_gt = b.u64_lt(bhi.clone(), Local(r_hi.clone()));
    let hi_eq = b.cmp(Local(r_hi.clone()), MirCmp::Eq, bhi.clone());
    let lo_lt = b.u64_lt(Local(r_lo.clone()), blo.clone());
    let lo_ge = b.cmp(lo_lt, MirCmp::Eq, C(0));
    let eq_ge = b.math(MirBinOp::BitAnd, hi_eq, lo_ge);
    let r_ge = b.math(MirBinOp::BitOr, hi_gt, eq_ge);
    let take = b.math(MirBinOp::BitOr, r_carry, r_ge);

    let bb_sub = b.bb("sub");
    let bb_qhi = b.bb("qhi");
    let bb_qlo = b.bb("qlo");
    let bb_next = b.bb("next");
    b.branch(take, &bb_sub, &bb_next);

    b.start(bb_sub);
    let (srlo, srhi) = b.sub128(Local(r_lo.clone()), Local(r_hi.clone()), blo, bhi);
    b.emit(MirStmt::Assign {
        dst: r_lo.clone(),
        val: srlo,
    });
    b.emit(MirStmt::Assign {
        dst: r_hi.clone(),
        val: srhi,
    });
    b.branch(ge64, &bb_qhi, &bb_qlo);

    b.start(bb_qhi);
    let qsh = b.math(MirBinOp::Sub, Local(idx.clone()), C(64));
    let qbit = b.math(MirBinOp::Shl, C(1), qsh);
    let nqhi = b.math(MirBinOp::BitOr, Local(q_hi.clone()), qbit);
    b.emit(MirStmt::Assign {
        dst: q_hi.clone(),
        val: nqhi,
    });
    b.term(MirTerminator::Jump(bb_next.clone()));

    b.start(bb_qlo);
    let qbitl = b.math(MirBinOp::Shl, C(1), Local(idx.clone()));
    let nqlo = b.math(MirBinOp::BitOr, Local(q_lo.clone()), qbitl);
    b.emit(MirStmt::Assign {
        dst: q_lo.clone(),
        val: nqlo,
    });
    b.term(MirTerminator::Jump(bb_next.clone()));

    b.start(bb_next);
    let next_i = b.math(MirBinOp::Sub, Local(idx.clone()), C(1));
    b.emit(MirStmt::Assign {
        dst: idx,
        val: next_i,
    });
    b.term(MirTerminator::Jump(bb_hdr));

    b.start(bb_done);
    for (off, val) in [q_lo, q_hi, r_lo, r_hi].into_iter().enumerate() {
        b.emit(MirStmt::StoreI64 {
            base: "out4".into(),
            idx: C(off as i64),
            val: Local(val),
            bounds_proven: true,
        });
    }
    b.term(MirTerminator::Return);
    b.finish(
        DIVMOD_U128_FN,
        vec![
            param("a_lo", MirType::I64),
            param("a_hi", MirType::I64),
            param("b_lo", MirType::I64),
            param("b_hi", MirType::I64),
            param("out4", MirType::PtrI64),
        ],
        MirType::Unit,
    )
}

fn build_f64_to_128_helper() -> MirFn {
    let mut b = MirBuilder::new();
    let bits = b.local("bits", MirType::I64);
    b.emit(MirStmt::BitcastF64ToI64 {
        dst: bits.clone(),
        val: Local("x".into()),
    });
    let neg = b.cmp(Local(bits.clone()), MirCmp::Lt, C(0));
    let raw_exp_sh = b.math(MirBinOp::UShr, Local(bits.clone()), C(52));
    let raw_exp = b.math(MirBinOp::BitAnd, raw_exp_sh, C(0x7FF));
    let exp = b.math(MirBinOp::Sub, raw_exp.clone(), C(1023));
    let frac = b.math(MirBinOp::BitAnd, Local(bits), C(0x000F_FFFF_FFFF_FFFF));
    let mant = b.math(MirBinOp::BitOr, frac, C(0x0010_0000_0000_0000));

    let out_lo = b.local("olo", MirType::I64);
    let out_hi = b.local("ohi", MirType::I64);
    let bb_zero = b.bb("zero");
    let bb_chk_neg_u = b.bb("chk_neg_u");
    let bb_chk_ov = b.bb("chk_ov");
    let bb_ov = b.bb("ov");
    let bb_small = b.bb("small");
    let bb_med = b.bb("med");
    let bb_big = b.bb("big");
    let bb_chk_mid = b.bb("chk_mid");
    let bb_chk_big = b.bb("chk_big");
    let bb_sign = b.bb("sign");
    let bb_neg = b.bb("neg");
    let bb_done = b.bb("done");

    // NaN (raw_exp == 2047 && frac != 0) or exp < 0 => 0
    let is_exp_neg = b.cmp(exp.clone(), MirCmp::Lt, C(0));
    let is_exp_max = b.cmp(raw_exp, MirCmp::Eq, C(0x7FF));
    let frac_bits = b.math(MirBinOp::BitAnd, mant.clone(), C(0x000F_FFFF_FFFF_FFFF));
    let frac_nz = b.cmp(frac_bits, MirCmp::Ne, C(0));
    let is_nan = b.math(MirBinOp::BitAnd, is_exp_max, frac_nz);
    let ret_zero = b.math(MirBinOp::BitOr, is_exp_neg, is_nan);
    b.branch(ret_zero, &bb_zero, &bb_chk_neg_u);

    b.start(bb_chk_neg_u);
    let is_u = b.cmp(Local("signed".into()), MirCmp::Eq, C(0));
    let neg_u = b.math(MirBinOp::BitAnd, is_u.clone(), neg.clone());
    b.branch(neg_u, &bb_zero, &bb_chk_ov);

    b.start(bb_zero);
    b.emit(MirStmt::Assign {
        dst: out_lo.clone(),
        val: C(0),
    });
    b.emit(MirStmt::Assign {
        dst: out_hi.clone(),
        val: C(0),
    });
    b.term(MirTerminator::Jump(bb_done.clone()));

    b.start(bb_chk_ov);
    let max_exp = b.local("max_exp", MirType::I64);
    let bb_me_s = b.bb("me_s");
    let bb_me_u = b.bb("me_u");
    let bb_me_d = b.bb("me_d");
    b.branch(Local("signed".into()), &bb_me_s, &bb_me_u);
    b.start(bb_me_s);
    b.emit(MirStmt::Assign {
        dst: max_exp.clone(),
        val: C(127),
    });
    b.term(MirTerminator::Jump(bb_me_d.clone()));
    b.start(bb_me_u);
    b.emit(MirStmt::Assign {
        dst: max_exp.clone(),
        val: C(128),
    });
    b.term(MirTerminator::Jump(bb_me_d.clone()));
    b.start(bb_me_d);

    let too_large = b.cmp(exp.clone(), MirCmp::Ge, Local(max_exp));
    b.branch(too_large, &bb_ov, &bb_chk_mid);

    b.start(bb_ov);
    let bb_ov_u = b.bb("ov_u");
    let bb_ov_s = b.bb("ov_s");
    let bb_ov_sn = b.bb("ov_sn");
    let bb_ov_sp = b.bb("ov_sp");
    b.branch(is_u, &bb_ov_u, &bb_ov_s);
    b.start(bb_ov_u);
    b.emit(MirStmt::Assign {
        dst: out_lo.clone(),
        val: C(-1),
    });
    b.emit(MirStmt::Assign {
        dst: out_hi.clone(),
        val: C(-1),
    });
    b.term(MirTerminator::Jump(bb_done.clone()));
    b.start(bb_ov_s);
    b.branch(neg.clone(), &bb_ov_sn, &bb_ov_sp);
    b.start(bb_ov_sn);
    b.emit(MirStmt::Assign {
        dst: out_lo.clone(),
        val: C(0),
    });
    b.emit(MirStmt::Assign {
        dst: out_hi.clone(),
        val: C(i64::MIN),
    });
    b.term(MirTerminator::Jump(bb_done.clone()));
    b.start(bb_ov_sp);
    b.emit(MirStmt::Assign {
        dst: out_lo.clone(),
        val: C(-1),
    });
    b.emit(MirStmt::Assign {
        dst: out_hi.clone(),
        val: C(i64::MAX),
    });
    b.term(MirTerminator::Jump(bb_done.clone()));

    b.start(bb_chk_mid);
    let le52 = b.cmp(exp.clone(), MirCmp::Le, C(52));
    b.branch(le52, &bb_small, &bb_chk_big);

    b.start(bb_small);
    let rsh = b.math(MirBinOp::Sub, C(52), exp.clone());
    let vlo = b.math(MirBinOp::UShr, mant.clone(), rsh);
    b.emit(MirStmt::Assign {
        dst: out_lo.clone(),
        val: vlo,
    });
    b.emit(MirStmt::Assign {
        dst: out_hi.clone(),
        val: C(0),
    });
    b.term(MirTerminator::Jump(bb_sign.clone()));

    b.start(bb_chk_big);
    let lsh = b.math(MirBinOp::Sub, exp, C(52));
    let lt64 = b.cmp(lsh.clone(), MirCmp::Lt, C(64));
    b.branch(lt64, &bb_med, &bb_big);

    b.start(bb_med);
    let inv = b.math(MirBinOp::Sub, C(64), lsh.clone());
    let mlo = b.math(MirBinOp::Shl, mant.clone(), lsh.clone());
    let mhi = b.math(MirBinOp::UShr, mant.clone(), inv);
    b.emit(MirStmt::Assign {
        dst: out_lo.clone(),
        val: mlo,
    });
    b.emit(MirStmt::Assign {
        dst: out_hi.clone(),
        val: mhi,
    });
    b.term(MirTerminator::Jump(bb_sign.clone()));

    b.start(bb_big);
    let lsh2 = b.math(MirBinOp::Sub, lsh, C(64));
    let bhi_v = b.math(MirBinOp::Shl, mant, lsh2);
    b.emit(MirStmt::Assign {
        dst: out_lo.clone(),
        val: C(0),
    });
    b.emit(MirStmt::Assign {
        dst: out_hi.clone(),
        val: bhi_v,
    });
    b.term(MirTerminator::Jump(bb_sign.clone()));

    b.start(bb_sign);
    let do_neg = b.math(MirBinOp::BitAnd, Local("signed".into()), neg);
    b.branch(do_neg, &bb_neg, &bb_done);

    b.start(bb_neg);
    let (nlo, nhi) = b.sub128(C(0), C(0), Local(out_lo.clone()), Local(out_hi.clone()));
    b.emit(MirStmt::Assign {
        dst: out_lo.clone(),
        val: nlo,
    });
    b.emit(MirStmt::Assign {
        dst: out_hi.clone(),
        val: nhi,
    });
    b.term(MirTerminator::Jump(bb_done.clone()));

    b.start(bb_done);
    b.emit(MirStmt::StoreI64 {
        base: "out".into(),
        idx: C(0),
        val: Local(out_lo),
        bounds_proven: true,
    });
    b.emit(MirStmt::StoreI64 {
        base: "out".into(),
        idx: C(1),
        val: Local(out_hi),
        bounds_proven: true,
    });
    b.term(MirTerminator::Return);
    b.finish(
        F64_TO_128_FN,
        vec![
            param("x", MirType::F64),
            param("signed", MirType::I64),
            param("out", MirType::PtrI64),
        ],
        MirType::Unit,
    )
}

fn build_i128_print_helper() -> MirFn {
    let mut b = MirBuilder::new();
    let buf = b.local("pbuf", MirType::PtrI64);
    b.emit(MirStmt::StackAllocWords {
        dst: buf.clone(),
        words: 6,
    });
    let dm = b.local("dm", MirType::PtrI64);
    b.emit(MirStmt::StackAllocWords {
        dst: dm.clone(),
        words: 4,
    });
    let cur_lo = b.local("clo", MirType::I64);
    let cur_hi = b.local("chi", MirType::I64);
    let is_neg = b.local("is_neg", MirType::I64);
    let pos = b.local("pos", MirType::I64);
    b.emit(MirStmt::Assign {
        dst: pos.clone(),
        val: C(48),
    });

    let hi_lt = b.cmp(Local("hi".into()), MirCmp::Lt, C(0));
    let neg_flag = b.math(MirBinOp::BitAnd, Local("signed".into()), hi_lt);
    b.emit(MirStmt::Assign {
        dst: is_neg.clone(),
        val: neg_flag.clone(),
    });

    let bb_neg = b.bb("neg");
    let bb_pos = b.bb("pos");
    let bb_loop = b.bb("loop");
    let bb_sign = b.bb("sign");
    let bb_minus = b.bb("minus");
    let bb_emit = b.bb("emit");
    b.branch(neg_flag, &bb_neg, &bb_pos);

    b.start(bb_neg);
    let (nlo, nhi) = b.sub128(C(0), C(0), Local("lo".into()), Local("hi".into()));
    b.emit(MirStmt::Assign {
        dst: cur_lo.clone(),
        val: nlo,
    });
    b.emit(MirStmt::Assign {
        dst: cur_hi.clone(),
        val: nhi,
    });
    b.term(MirTerminator::Jump(bb_loop.clone()));

    b.start(bb_pos);
    b.emit(MirStmt::Assign {
        dst: cur_lo.clone(),
        val: Local("lo".into()),
    });
    b.emit(MirStmt::Assign {
        dst: cur_hi.clone(),
        val: Local("hi".into()),
    });
    b.term(MirTerminator::Jump(bb_loop.clone()));

    b.start(bb_loop.clone());
    b.emit(MirStmt::Call {
        dst: None,
        callee: DIVMOD_U128_FN.into(),
        args: vec![
            (Local(cur_lo.clone()), MirType::I64),
            (Local(cur_hi.clone()), MirType::I64),
            (C(10), MirType::I64),
            (C(0), MirType::I64),
            (Local(dm.clone()), MirType::PtrI64),
        ],
    });
    let rem = b.local("rem", MirType::I64);
    b.emit(MirStmt::LoadI64 {
        dst: rem.clone(),
        base: dm.clone(),
        idx: C(2),
        bounds_proven: true,
    });
    let digit = b.math(MirBinOp::Add, Local(rem), C(48));
    let next_pos = b.math(MirBinOp::Sub, Local(pos.clone()), C(1));
    b.emit(MirStmt::Assign {
        dst: pos.clone(),
        val: next_pos,
    });
    b.emit(MirStmt::StoreU8 {
        base: buf.clone(),
        idx: Local(pos.clone()),
        val: digit,
    });
    let qlo = b.local("qlo", MirType::I64);
    let qhi = b.local("qhi", MirType::I64);
    b.emit(MirStmt::LoadI64 {
        dst: qlo.clone(),
        base: dm.clone(),
        idx: C(0),
        bounds_proven: true,
    });
    b.emit(MirStmt::LoadI64 {
        dst: qhi.clone(),
        base: dm,
        idx: C(1),
        bounds_proven: true,
    });
    b.emit(MirStmt::Assign {
        dst: cur_lo,
        val: Local(qlo.clone()),
    });
    b.emit(MirStmt::Assign {
        dst: cur_hi,
        val: Local(qhi.clone()),
    });
    let rem_nz = b.math(MirBinOp::BitOr, Local(qlo), Local(qhi));
    let again = b.cmp(rem_nz, MirCmp::Ne, C(0));
    b.branch(again, &bb_loop, &bb_sign);

    b.start(bb_sign);
    b.branch(Local(is_neg), &bb_minus, &bb_emit);

    b.start(bb_minus);
    let mpos = b.math(MirBinOp::Sub, Local(pos.clone()), C(1));
    b.emit(MirStmt::Assign {
        dst: pos.clone(),
        val: mpos,
    });
    b.emit(MirStmt::StoreU8 {
        base: buf.clone(),
        idx: Local(pos.clone()),
        val: C(45),
    });
    b.term(MirTerminator::Jump(bb_emit.clone()));

    b.start(bb_emit);
    let start_ptr = b.local("sptr", MirType::PtrI64);
    b.emit(MirStmt::PtrOffset {
        dst: start_ptr.clone(),
        base: buf,
        bytes: Local(pos.clone()),
    });
    let len = b.math(MirBinOp::Sub, C(48), Local(pos));
    b.emit(MirStmt::PrintBytes {
        ptr: Local(start_ptr),
        len,
    });
    b.term(MirTerminator::Return);
    b.finish(
        PRINT_128_FN,
        vec![
            param("lo", MirType::I64),
            param("hi", MirType::I64),
            param("signed", MirType::I64),
        ],
        MirType::Unit,
    )
}
