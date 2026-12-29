//! cranelift-object's optional .eh_frame writer only handles DWARF. Serialize
//! the backend's native Windows unwind codes with image-relative relocations.
use super::{CraneliftError, err};
use cranelift_codegen::{Context, isa::unwind::UnwindInfo};
use cranelift_module::{FuncId, Module};
use cranelift_object::{
    ObjectModule, ObjectProduct,
    object::{
        ComdatKind, RelocationEncoding, RelocationFlags, RelocationKind, SectionKind,
        write::{Comdat, Relocation},
    },
};

// MSVC resolves direct REL32 calls through import-library thunks if needed.
// A GOT-style .refptr would keep even unreachable host services alive.
pub(super) fn direct_references(ctx: &mut Context) {
    for func in ctx.func.dfg.ext_funcs.values_mut() {
        func.colocated = true;
    }
    for data in ctx.func.global_values.values_mut() {
        if let cranelift_codegen::ir::GlobalValueData::Symbol { colocated, .. } = data {
            *colocated = true;
        }
    }
}

pub(super) struct Record {
    id: FuncId,
    bytes: Vec<u8>,
}

pub(super) fn record(
    module: &ObjectModule,
    id: FuncId,
    ctx: &Context,
) -> Result<Record, CraneliftError> {
    let code = ctx
        .compiled_code()
        .ok_or_else(|| err("missing compiled Win64 body".into()))?;
    let Some(UnwindInfo::WindowsX64(info)) = code
        .create_unwind_info(module.isa())
        .map_err(|e| err(format!("Win64 prologue: {e}")))?
    else {
        return Err(err("missing Windows x64 unwind information".into()));
    };
    let mut bytes = vec![0; info.emit_size()];
    info.emit(&mut bytes);
    Ok(Record { id, bytes })
}

impl Record {
    pub(super) fn emit(self, product: &mut ObjectProduct) -> Result<(), CraneliftError> {
        let function = product.function_symbol(self.id);
        let obj = &mut product.object;
        let text = obj
            .symbol(function)
            .section
            .id()
            .ok_or_else(|| err("missing COFF text section".into()))?;
        // LLD expects the section definition before the COMDAT key. Cranelift
        // declares all functions before their sections. Each function starts at
        // offset zero, so earlier relocations can also name the section itself.
        let key = obj.section_symbol(text);
        let definition = obj.symbol_mut(key);
        let section = cranelift_object::object::write::Symbol {
            name: definition.name.clone(),
            ..*definition
        };
        let body = std::mem::replace(obj.symbol_mut(function), section);
        if body.value != 0 {
            return Err(err(
                "Win64 COMDAT requires one function at offset zero".into()
            ));
        }
        let size = body.size as i64;
        *obj.symbol_mut(key) = body;
        let function = key;
        let xdata = obj.add_section(Vec::new(), b".xdata".to_vec(), SectionKind::ReadOnlyData);
        let pdata = obj.add_section(Vec::new(), b".pdata".to_vec(), SectionKind::ReadOnlyData);
        obj.append_section_data(xdata, &self.bytes, 4);
        obj.append_section_data(pdata, &[0; 12], 4);
        let info = obj.section_symbol(xdata);
        // RUNTIME_FUNCTION is three RVAs: begin, exclusive end, UNWIND_INFO.
        for (offset, symbol, addend) in [(0, function, 0), (4, function, size), (8, info, 0)] {
            obj.add_relocation(
                pdata,
                Relocation {
                    offset,
                    symbol,
                    addend,
                    flags: RelocationFlags::Generic {
                        kind: RelocationKind::ImageOffset,
                        encoding: RelocationEncoding::Generic,
                        size: 32,
                    },
                },
            )
            .map_err(|e| err(format!("Win64 unwind relocation: {e}")))?;
        }
        // Linker /OPT:REF must discard the metadata with its owning function.
        obj.section_symbol(pdata);
        obj.add_comdat(Comdat {
            kind: ComdatKind::NoDuplicates,
            symbol: function,
            sections: vec![text, xdata, pdata],
        });
        Ok(())
    }
}
