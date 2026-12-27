use trout_mir::{MirCmp, MirType};

pub(super) fn mir_ty_to_llvm(ty: MirType) -> &'static str {
    match ty {
        MirType::I64 => "i64",
        MirType::F32 => "float",
        MirType::F64 => "double",
        MirType::Bool => "i64",
        MirType::PtrI64 | MirType::PtrF64 | MirType::PoolPtr | MirType::SliceResPtr => "ptr",
        MirType::Unit => "void",
    }
}

pub(super) fn llvm_cmp(cmp: MirCmp) -> &'static str {
    match cmp {
        MirCmp::Eq => "eq",
        MirCmp::Ne => "ne",
        MirCmp::Lt => "slt",
        MirCmp::Le => "sle",
        MirCmp::Gt => "sgt",
        MirCmp::Ge => "sge",
        MirCmp::ULt => "ult",
    }
}
