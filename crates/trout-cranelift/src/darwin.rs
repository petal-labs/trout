//! Cranelift supports inline ARM64 page probes but has no Darwin outline probe
//! calling convention. Enter large fixed frames through a small native wrapper,
//! so the platform probe runs before the callee moves SP. Cranelift also probes
//! the final machine frame inline, including alignment, spills and outgoing args.
use super::{CraneliftError, err};
use cranelift_codegen::{
    Context,
    ir::{AbiParam, InstBuilder, types},
};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{FuncId, Linkage, Module, ModuleError};
use cranelift_object::ObjectModule;
use trout_check::{TargetProfile, target::DARWIN_LARGE_FRAME_BYTES};

pub(super) fn define(
    module: &mut ObjectModule,
    id: FuncId,
    body: &mut Context,
    target: TargetProfile,
) -> Result<(), CraneliftError> {
    let fixed: u64 = body
        .func
        .sized_stack_slots
        .values()
        .map(|slot| u64::from(slot.size))
        .sum();
    if fixed > i32::MAX as u64 {
        return Err(err("native stack frame too large".into()));
    }
    if target == TargetProfile::MACOS_ARM64 && fixed >= DARWIN_LARGE_FRAME_BYTES {
        define_probed(module, id, body, fixed.next_multiple_of(target.stack_align))
    } else {
        module
            .define_function(id, body)
            .map_err(CraneliftError::from)
    }
}

fn define_probed(
    module: &mut ObjectModule,
    id: FuncId,
    body: &mut Context,
    bytes: u64,
) -> Result<(), CraneliftError> {
    let sig = body.func.signature.clone();
    let inner = module.declare_anonymous_function(&sig)?;
    module.define_function(inner, body)?;

    let mut probe_sig = module.make_signature();
    probe_sig.params.push(AbiParam::new(types::I64));
    let probe = module.declare_function("trout_rt_probe_stack", Linkage::Import, &probe_sig)?;
    let mut wrapper = module.make_context();
    wrapper.func.signature = sig;
    let check = module.declare_func_in_func(probe, &mut wrapper.func);
    let callee = module.declare_func_in_func(inner, &mut wrapper.func);
    let mut frontend = FunctionBuilderContext::new();
    let mut builder = FunctionBuilder::new(&mut wrapper.func, &mut frontend);
    let entry = builder.create_block();
    builder.append_block_params_for_function_params(entry);
    builder.switch_to_block(entry);
    builder.seal_block(entry);
    let args = builder.block_params(entry).to_vec();
    let size = builder.ins().iconst(types::I64, bytes as i64);
    builder.ins().call(check, &[size]);
    let call = builder.ins().call(callee, &args);
    let returns = builder.inst_results(call).to_vec();
    builder.ins().return_(&returns);
    builder.finalize(module.target_config());
    module
        .define_function(id, &mut wrapper)
        .map_err(CraneliftError::from)
}

impl From<ModuleError> for CraneliftError {
    fn from(value: ModuleError) -> Self {
        err(format!("defining function failed: {value}"))
    }
}
