use std::path::Path;
use trout_llvm::{LinkInputs, LlvmError, LtoMode, NativeEntry, link_native};
use trout_mir::MirType;

pub fn link_program(
    ret: MirType,
    obj: &[u8],
    lto: LtoMode,
    opt: &str,
    bin: &Path,
    dir: &Path,
) -> Result<(), LlvmError> {
    let entry: &[u8] = match ret {
        MirType::Unit => include_bytes!(concat!(env!("OUT_DIR"), "/main-unit.o")),
        MirType::I64 | MirType::Bool => include_bytes!(concat!(env!("OUT_DIR"), "/main-i64.o")),
        _ => {
            return Err(LlvmError {
                message: "main must return unit or an integer exit code".into(),
            });
        }
    };
    link(NativeEntry::Object(entry), obj, lto, opt, bin, dir)
}

pub fn link(
    entry: NativeEntry<'_>,
    object: &[u8],
    lto: LtoMode,
    opt: &str,
    bin: &Path,
    dir: &Path,
) -> Result<(), LlvmError> {
    let inputs = LinkInputs {
        entry,
        object,
        runtime: Some((
            include_bytes!(env!("TROUT_RUNTIME_ARCHIVE")),
            env!("TROUT_RUNTIME_LINK_LIBS"),
        )),
    };
    link_native(inputs, lto, opt, bin, dir)
}
