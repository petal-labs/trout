use super::*;
use MirOperand::{ConstI64 as C, Local};
use trout_runtime::standard_io::Op;

impl FnLowerer<'_> {
    pub(super) fn crypto_buffers(
        &mut self,
        args: &[CallArg],
        ops: &[Op],
    ) -> Result<LoweredVal, LowerError> {
        if args.len() != ops.len() {
            return Err(err("incorrect number of crypto buffers"));
        }
        // Evaluate every argument first. A nested call or an await must complete
        // before any provider state is staged in the thread-local runtime.
        let mut views = Vec::with_capacity(args.len());
        for (arg, &op) in args.iter().zip(ops) {
            let (ty, ptr, len, _) = self.view_parts(&arg.expr)?;
            let mode = if op.writes() {
                ParamMode::Mut
            } else {
                ParamMode::In
            };
            if ty != ResolvedTy::Bytes || arg.mode != mode {
                return Err(err(
                    "crypto requires Bytes inputs and a mut Bytes destination",
                ));
            }
            views.push((op, ptr, len));
        }
        let (finish, dest, dest_len) = views.pop().expect("crypto operation has buffers");
        for (op, ptr, len) in views {
            let arg = if op == Op::HkdfInfo {
                dest_len.clone()
            } else {
                C(0)
            };
            self.call_buffer(op, ptr, len, arg, C(0));
        }
        Ok(LoweredVal::Scalar {
            op: self.call_buffer(finish, dest, dest_len, C(0), C(0)),
            ty: ResolvedTy::Int(IntKind::I64),
        })
    }

    pub(super) fn resource_base(&mut self, header: &str) -> String {
        let base = self.fresh_local("resource_base", MirType::PtrI64);
        self.emit(MirStmt::LoadPtr {
            dst: base.clone(),
            base: header.into(),
            idx: C(0),
        });
        base
    }

    fn resource_owner(&mut self, arg: &CallArg) -> Result<MirOperand, LowerError> {
        let header = self.extract_pool_arg(arg, "resource owner")?;
        Ok(Local(self.resource_base(&header)))
    }

    pub(super) fn buffer_op(&mut self, op: Op, args: &[CallArg]) -> Result<LoweredVal, LowerError> {
        let mut path = None;
        let (buf, arg, owner) = match (op, args) {
            (Op::FileRename | Op::FileReadDir, [first, second]) => {
                let (ty, ptr, len, _) = self.view_parts(&first.expr)?;
                if ty != ResolvedTy::Str {
                    return Err(err("filesystem path requires Str"));
                }
                path = Some((ptr, len));
                (second, C(0), C(0))
            }
            (
                Op::FileExists
                | Op::FileIsFile
                | Op::FileIsDir
                | Op::FileMkdir
                | Op::FileMkdirAll
                | Op::FileRemoveFile
                | Op::FileRemoveDir,
                [b],
            ) => (b, C(0), C(0)),
            (
                Op::FileOpen | Op::FileCreate | Op::FileAppend | Op::NetListen | Op::NetUdpBind,
                [p, b],
            ) => (b, C(0), self.resource_owner(p)?),
            (
                Op::NetAccept
                | Op::NetConnect
                | Op::TlsSystem
                | Op::TlsRoot
                | Op::TlsMutualRoot
                | Op::TlsMutualRootFile
                | Op::TlsPrepareListener
                | Op::TlsAccept,
                [p, b, a],
            ) => (b, self.int_expr(&a.expr)?, self.resource_owner(p)?),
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
        // Evaluate both views before staging a path. No user code or scheduler yield can
        // interleave the two runtime calls, even when an argument itself performs I/O.
        if let Some((path, len)) = path {
            self.call_buffer(Op::FileTarget, path, len, C(0), C(0));
        }
        Ok(LoweredVal::Scalar {
            op: self.call_buffer(op, ptr, len, arg, owner),
            ty: ResolvedTy::Int(IntKind::I64),
        })
    }

    fn call_buffer(
        &mut self,
        op: Op,
        ptr: String,
        len: MirOperand,
        arg: MirOperand,
        owner: MirOperand,
    ) -> MirOperand {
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
        self.suspendable_call(op, name, params)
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
