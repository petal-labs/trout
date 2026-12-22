use super::*;
use MirOperand::{ConstI64 as C, Local};
use trout_runtime::standard_io::Op;

impl FnLowerer<'_> {
    pub(super) fn buffer_op(&mut self, op: Op, args: &[CallArg]) -> Result<LoweredVal, LowerError> {
        let (buf, arg, owner) = match (op, args) {
            (Op::FileOpen | Op::FileCreate, [p, b]) => {
                (b, C(0), Local(self.extract_pool_arg(p, "file owner")?))
            }
            (_, [b, a]) => (b, self.int_expr(&a.expr)?, C(0)),
            _ => return Err(err("invalid runtime buffer operation")),
        };
        let (ty, ptr, len, _) = self.view_parts(&buf.expr)?;
        if op.writes() {
            if buf.mode != ParamMode::Mut || ty != ResolvedTy::Bytes {
                return Err(err("runtime destination requires mut Bytes"));
            }
        } else if !matches!(ty, ResolvedTy::Bytes | ResolvedTy::Str) {
            return Err(err("runtime input requires Str or Bytes"));
        }
        let mut params = vec![
            (C(op as i64), MirType::I64),
            (Local(ptr), MirType::PtrI64),
            (len, MirType::I64),
            (arg, MirType::I64),
        ];
        let name = if op.writes() {
            "trout_rt_output"
        } else {
            params.push((owner, MirType::PtrI64));
            "trout_rt_input"
        };
        Ok(LoweredVal::Scalar {
            op: self.runtime_call(name, MirType::I64, params),
            ty: ResolvedTy::Int(IntKind::I64),
        })
    }
    pub(super) fn key_bytes(
        &mut self,
        k: &CallArg,
        i: Option<&CallArg>,
    ) -> Result<LoweredVal, LowerError> {
        let val = self.lower_expr(&k.expr, None)?;
        let result = match val {
            LoweredVal::Scalar {
                op,
                ty: ResolvedTy::Int(kind),
            } => {
                let width = match kind {
                    IntKind::U8 | IntKind::I8 | IntKind::Bool => 1,
                    IntKind::U16 | IntKind::I16 => 2,
                    IntKind::I32 | IntKind::U32 => 4,
                    _ => 8,
                };
                if let Some(i) = i {
                    let idx = self.int_expr(&i.expr)?;
                    let lane = self.math(MirBinOp::BitAnd, idx.clone(), C(7));
                    let shift = self.math(MirBinOp::Mul, lane, C(8));
                    let raw = self.math(MirBinOp::UShr, op, shift);
                    let b = self.math(MirBinOp::BitAnd, raw, C(255));
                    let lo = self.compare(idx.clone(), MirCmp::Lt, C(0));
                    let hi = self.compare(idx, MirCmp::Ge, C(width));
                    let invalid = self.math(MirBinOp::BitOr, lo, hi);
                    let mask = self.math(MirBinOp::Sub, C(0), invalid);
                    self.math(MirBinOp::BitOr, b, mask)
                } else {
                    C(width)
                }
            }
            v if matches!(v.ty(), ResolvedTy::Str | ResolvedTy::StrLit) => {
                let (ty, data, len, width) = self.parts(v)?;
                if let Some(i) = i {
                    return self.octet_at(ty, data, len, width, i);
                }
                len
            }
            _ => return Err(err("hash keys must be integers, bool or immutable Str")),
        };
        Ok(LoweredVal::Scalar {
            op: result,
            ty: ResolvedTy::Int(IntKind::I64),
        })
    }
}
