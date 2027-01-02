//! Fast Development Backend (`trout-cranelift`): lowers shared `trout-mir` (specialized
//! slice+pool kernels AND general structs, enums, `match`, `?`, loops, recursion, `f64`,
//! and monomorphized generics) to native host machine code (`.o`) via Cranelift with zero `unsafe`.

mod darwin;
mod win64;

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{
    AbiParam, InstBuilder, MemFlagsData, StackSlotData, StackSlotKind, types,
};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_module::{DataDescription, DataId, FuncId, Linkage, Module};
use cranelift_object::{ObjectBuilder, ObjectModule};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use trout_check::TargetProfile;
use trout_mir::{
    CAbiSig, CAbiTy, MirBinOp, MirBitUnOp, MirCmp, MirFn, MirModule, MirOperand, MirStmt,
    MirTerminator, MirType,
};

#[derive(Debug)]
pub struct CraneliftArtifact {
    pub object_bytes: Vec<u8>,
    pub clif_ir: String,
    pub compile_time: Duration,
}

#[derive(Debug, Clone)]
pub struct CraneliftError {
    pub message: String,
}

impl std::fmt::Display for CraneliftError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cranelift backend error: {}", self.message)
    }
}

impl std::error::Error for CraneliftError {}

/// The Cranelift type and extension of a C scalar as its declaration spells it. Narrow
/// integers carry the extension the C ABI requires of the caller.
fn c_abi_param(ty: CAbiTy) -> AbiParam {
    let param = AbiParam::new(match ty {
        CAbiTy::Bool | CAbiTy::I8 | CAbiTy::U8 => types::I8,
        CAbiTy::I16 | CAbiTy::U16 => types::I16,
        CAbiTy::I32 | CAbiTy::U32 => types::I32,
        CAbiTy::I64 | CAbiTy::U64 | CAbiTy::Void => types::I64,
        CAbiTy::F32 => types::F32,
        CAbiTy::F64 => types::F64,
    });
    match ty {
        CAbiTy::I8 | CAbiTy::I16 | CAbiTy::I32 => param.sext(),
        CAbiTy::Bool | CAbiTy::U8 | CAbiTy::U16 | CAbiTy::U32 => param.uext(),
        _ => param,
    }
}

fn mir_ty_to_clif(ty: MirType, ptr_ty: types::Type) -> types::Type {
    match ty {
        MirType::F32 => types::F32,
        MirType::F64 => types::F64,
        MirType::PtrI64 | MirType::PtrF64 | MirType::PoolPtr | MirType::SliceResPtr => ptr_ty,
        MirType::I64 | MirType::Bool | MirType::Unit => types::I64,
    }
}

struct RuntimeHelpers {
    print_i64: Option<FuncId>,
    print_f64: Option<FuncId>,
    print_str: Option<FuncId>,
    print_bytes: Option<FuncId>,
    trap: Option<FuncId>,
    str_data: BTreeMap<String, DataId>,
}

/// Compiles a shared `MirModule` into a native host `.o` object file via Cranelift.
pub fn compile_mir_to_object(mir: &MirModule) -> Result<CraneliftArtifact, CraneliftError> {
    compile_mir_to_object_for_target(mir, TargetProfile::host().map_err(err)?)
}

pub fn compile_mir_to_object_for_target(
    mir: &MirModule,
    target: TargetProfile,
) -> Result<CraneliftArtifact, CraneliftError> {
    let windows = target == TargetProfile::WINDOWS_X64;
    let start = Instant::now();

    let mut flag_builder = settings::builder();
    flag_builder
        .set("opt_level", "speed")
        .map_err(|e| err(format!("failed setting opt_level: {e}")))?;
    flag_builder
        .set("is_pic", "true")
        .map_err(|e| err(format!("failed setting is_pic: {e}")))?;

    for (name, value) in [
        ("enable_probestack", "true"),
        ("probestack_strategy", "inline"),
    ] {
        flag_builder
            .set(name, value)
            .map_err(|e| err(e.to_string()))?;
    }
    let triple = target
        .triple
        .parse()
        .map_err(|_| err("invalid target triple".into()))?;
    let isa_builder = cranelift_codegen::isa::lookup(triple)
        .map_err(|e| err(format!("unsupported ISA for {}: {e}", target.triple)))?;
    let isa = isa_builder
        .finish(settings::Flags::new(flag_builder))
        .map_err(|e| err(format!("failed building host ISA: {e}")))?;

    let mut obj_builder = ObjectBuilder::new(
        isa,
        mir.name.clone(),
        cranelift_module::default_libcall_names(),
    )
    .map_err(|e| err(format!("ObjectBuilder failed: {e}")))?;
    if windows {
        obj_builder.per_function_section(true);
    }
    let mut module = ObjectModule::new(obj_builder);
    let mut unwind = Vec::new();

    let target_cfg = module.target_config();
    let ptr_ty = target_cfg.pointer_type();
    let mut func_ids: BTreeMap<String, FuncId> = BTreeMap::new();

    // Pass 1: Declare all functions with their exact MirParam & MirType return signatures.
    for mfn in &mir.functions {
        let mut sig = module.make_signature();
        for p in &mfn.params {
            sig.params.push(AbiParam::new(mir_ty_to_clif(p.ty, ptr_ty)));
        }
        if mfn.ret_ty != MirType::Unit {
            sig.returns
                .push(AbiParam::new(mir_ty_to_clif(mfn.ret_ty, ptr_ty)));
        }
        let id = module
            .declare_function(
                &mfn.export_name,
                if mfn.exported {
                    Linkage::Export
                } else {
                    Linkage::Local
                },
                &sig,
            )
            .map_err(|e| {
                err(format!(
                    "declare_function `{}` failed: {e}",
                    mfn.export_name
                ))
            })?;
        func_ids.insert(mfn.export_name.clone(), id);
    }

    // Declare quarantined external C ABI functions (`trusted extern "C"`) as `Linkage::Import`.
    let mut c_abis: BTreeMap<String, CAbiSig> = BTreeMap::new();
    for ext in &mir.extern_fns {
        let mut sig = module.make_signature();
        if let Some(abi) = &ext.c_abi {
            sig.params
                .extend(abi.params.iter().map(|&t| c_abi_param(t)));
            if abi.ret != CAbiTy::Void {
                sig.returns.push(c_abi_param(abi.ret));
            }
            c_abis.insert(ext.name.clone(), abi.clone());
        } else {
            for &pty in &ext.params {
                sig.params.push(AbiParam::new(mir_ty_to_clif(pty, ptr_ty)));
            }
            if ext.ret_ty != MirType::Unit {
                sig.returns
                    .push(AbiParam::new(mir_ty_to_clif(ext.ret_ty, ptr_ty)));
            }
        }
        let id = module
            .declare_function(&ext.name, Linkage::Import, &sig)
            .map_err(|e| err(format!("declare extern `{}` failed: {e}", ext.name)))?;
        func_ids.insert(ext.name.clone(), id);
    }

    // Declare host print/trap runtime helpers ONLY if referenced by the module
    let mut helpers = RuntimeHelpers {
        print_i64: None,
        print_f64: None,
        print_str: None,
        print_bytes: None,
        trap: None,
        str_data: BTreeMap::new(),
    };
    if mir.uses_print_i64() {
        let mut sig = module.make_signature();
        sig.params.push(AbiParam::new(types::I64));
        let id = module
            .declare_function("trout_rt_print_i64", Linkage::Import, &sig)
            .map_err(|e| err(format!("declare print_i64 failed: {e}")))?;
        helpers.print_i64 = Some(id);
    }
    if mir.uses_print_f64() {
        let mut sig = module.make_signature();
        sig.params.push(AbiParam::new(types::F64));
        let id = module
            .declare_function("trout_rt_print_f64", Linkage::Import, &sig)
            .map_err(|e| err(format!("declare print_f64 failed: {e}")))?;
        helpers.print_f64 = Some(id);
    }
    if mir.uses_print_str() {
        let mut sig = module.make_signature();
        sig.params.push(AbiParam::new(ptr_ty));
        let id = module
            .declare_function("trout_rt_print_str", Linkage::Import, &sig)
            .map_err(|e| err(format!("declare print_str failed: {e}")))?;
        helpers.print_str = Some(id);
    }
    {
        let mut str_idx = 0usize;
        for mfn in &mir.functions {
            for blk in &mfn.blocks {
                for stmt in &blk.stmts {
                    if let MirStmt::PrintStr { text } | MirStmt::ByteLiteral { text, .. } = stmt
                        && !helpers.str_data.contains_key(text)
                    {
                        let sym = format!("trout_str_{str_idx}");
                        str_idx += 1;
                        let did = module
                            .declare_data(&sym, Linkage::Local, false, false)
                            .map_err(|e| err(format!("declare_data failed: {e}")))?;
                        let mut dd = DataDescription::new();
                        let mut bytes = text.as_bytes().to_vec();
                        bytes.push(0);
                        dd.define(bytes.into_boxed_slice());
                        module
                            .define_data(did, &dd)
                            .map_err(|e| err(format!("define_data failed: {e}")))?;
                        helpers.str_data.insert(text.clone(), did);
                    }
                }
            }
        }
    }
    if mir.uses_print_bytes() {
        let mut sig = module.make_signature();
        sig.params.push(AbiParam::new(ptr_ty));
        sig.params.push(AbiParam::new(types::I64));
        let id = module
            .declare_function("trout_rt_print_bytes", Linkage::Import, &sig)
            .map_err(|e| err(format!("declare print_bytes failed: {e}")))?;
        helpers.print_bytes = Some(id);
    }
    if mir.uses_trap() {
        let mut sig = module.make_signature();
        sig.params.push(AbiParam::new(types::I64));
        let id = module
            .declare_function("trout_rt_trap", Linkage::Import, &sig)
            .map_err(|e| err(format!("declare trap failed: {e}")))?;
        helpers.trap = Some(id);
    }

    let mut ctx = module.make_context();
    let mut fb_ctx = FunctionBuilderContext::new();
    let mut clif_ir = String::new();

    // Pass 2: Lower each MirFn to Cranelift CLIF IR and compile to native machine code.
    for mfn in &mir.functions {
        let id = func_ids[&mfn.export_name];
        module.clear_context(&mut ctx);
        ctx.func.signature = module.make_signature();
        for p in &mfn.params {
            ctx.func
                .signature
                .params
                .push(AbiParam::new(mir_ty_to_clif(p.ty, ptr_ty)));
        }
        if mfn.ret_ty != MirType::Unit {
            ctx.func
                .signature
                .returns
                .push(AbiParam::new(mir_ty_to_clif(mfn.ret_ty, ptr_ty)));
        }

        lower_fn_to_clif(
            mfn,
            mir.pool_slice_overhead,
            target_cfg,
            &func_ids,
            &c_abis,
            &helpers,
            &mut module,
            &mut ctx,
            &mut fb_ctx,
        )?;
        if windows {
            win64::direct_references(&mut ctx);
        }
        clif_ir.push_str(&format!("; --- {} ---\n{}\n", mfn.export_name, ctx.func));

        darwin::define(&mut module, id, &mut ctx, target)?;
        if windows {
            unwind.push(win64::record(&module, id, &ctx)?);
        }
    }

    let mut product = module.finish();
    for record in unwind {
        record.emit(&mut product)?;
    }
    let object_bytes = product
        .emit()
        .map_err(|e| err(format!("object emit failed: {e}")))?;

    Ok(CraneliftArtifact {
        object_bytes,
        clif_ir,
        compile_time: start.elapsed(),
    })
}

#[allow(clippy::too_many_arguments)]
fn lower_fn_to_clif(
    mfn: &MirFn,
    pool_overhead: u64,
    target_cfg: cranelift_codegen::isa::TargetFrontendConfig,
    func_ids: &BTreeMap<String, FuncId>,
    c_abis: &BTreeMap<String, CAbiSig>,
    helpers: &RuntimeHelpers,
    module: &mut ObjectModule,
    ctx: &mut cranelift_codegen::Context,
    fb_ctx: &mut FunctionBuilderContext,
) -> Result<(), CraneliftError> {
    let ptr_ty = target_cfg.pointer_type();
    let mut builder = FunctionBuilder::new(&mut ctx.func, fb_ctx);
    let trusted_mem = MemFlagsData::trusted();

    let mut block_map = BTreeMap::new();
    for blk in &mfn.blocks {
        let bb = builder.create_block();
        block_map.insert(blk.label.clone(), bb);
    }

    let mut vars: BTreeMap<String, Variable> = BTreeMap::new();
    let mut param_vars = Vec::with_capacity(mfn.params.len());
    for p in &mfn.params {
        let v = builder.declare_var(mir_ty_to_clif(p.ty, ptr_ty));
        vars.insert(p.name.clone(), v);
        param_vars.push(v);
    }
    for (lname, lty) in &mfn.locals {
        let v = builder.declare_var(mir_ty_to_clif(*lty, ptr_ty));
        vars.insert(lname.clone(), v);
    }

    let entry_bb = block_map[&mfn.blocks[0].label];
    builder.append_block_params_for_function_params(entry_bb);
    builder.switch_to_block(entry_bb);
    let entry_params = builder.block_params(entry_bb).to_vec();
    for (v, val) in param_vars.into_iter().zip(entry_params) {
        builder.def_var(v, val);
    }

    // Zero-initialize all locals in entry so every SSA merge across branches is always well-defined.
    for (lname, lty) in &mfn.locals {
        let zero = match lty {
            MirType::F32 => builder.ins().f32const(0.0),
            MirType::F64 => builder.ins().f64const(0.0),
            MirType::PtrI64 | MirType::PtrF64 | MirType::PoolPtr | MirType::SliceResPtr => {
                builder.ins().iconst(ptr_ty, 0)
            }
            MirType::I64 | MirType::Bool | MirType::Unit => builder.ins().iconst(types::I64, 0),
        };
        builder.def_var(vars[lname], zero);
    }

    for (idx, blk) in mfn.blocks.iter().enumerate() {
        if idx > 0 {
            builder.switch_to_block(block_map[&blk.label]);
        }

        for stmt in &blk.stmts {
            match stmt {
                MirStmt::ProvenAssume { .. } => {}
                MirStmt::Assign { dst, val } => {
                    let v = eval_operand(val, &vars, &mut builder)?;
                    builder.def_var(vars[dst], v);
                }
                MirStmt::BinOp {
                    dst, op, lhs, rhs, ..
                } => {
                    let l = eval_operand(lhs, &vars, &mut builder)?;
                    let r = eval_operand(rhs, &vars, &mut builder)?;
                    let res = match op {
                        MirBinOp::Add => builder.ins().iadd(l, r),
                        MirBinOp::Sub => builder.ins().isub(l, r),
                        MirBinOp::Mul => builder.ins().imul(l, r),
                        MirBinOp::UDiv => builder.ins().udiv(l, r),
                        MirBinOp::URem => builder.ins().urem(l, r),
                        MirBinOp::UShr => builder.ins().ushr(l, r),
                        MirBinOp::Div => builder.ins().sdiv(l, r),
                        MirBinOp::Rem => builder.ins().srem(l, r),
                        MirBinOp::Shl => builder.ins().ishl(l, r),
                        MirBinOp::Shr => builder.ins().sshr(l, r),
                        MirBinOp::BitAnd => builder.ins().band(l, r),
                        MirBinOp::BitOr => builder.ins().bor(l, r),
                        MirBinOp::BitXor => builder.ins().bxor(l, r),
                        MirBinOp::Rotl => builder.ins().rotl(l, r),
                        MirBinOp::Rotr => builder.ins().rotr(l, r),
                        MirBinOp::Rotl32 | MirBinOp::Rotr32 => {
                            let l32 = builder.ins().ireduce(types::I32, l);
                            let r32 = builder.ins().ireduce(types::I32, r);
                            let rot = if matches!(op, MirBinOp::Rotl32) {
                                builder.ins().rotl(l32, r32)
                            } else {
                                builder.ins().rotr(l32, r32)
                            };
                            builder.ins().uextend(types::I64, rot)
                        }
                    };
                    builder.def_var(vars[dst], res);
                }
                MirStmt::BitUnOp { dst, op, val } => {
                    let v = eval_operand(val, &vars, &mut builder)?;
                    let res = match op {
                        MirBitUnOp::Clz => builder.ins().clz(v),
                        MirBitUnOp::Ctz => builder.ins().ctz(v),
                        MirBitUnOp::Popcnt => builder.ins().popcnt(v),
                        MirBitUnOp::Bswap => builder.ins().bswap(v),
                    };
                    builder.def_var(vars[dst], res);
                }
                MirStmt::F32BinOp { dst, op, lhs, rhs } => {
                    let l = eval_operand(lhs, &vars, &mut builder)?;
                    let r = eval_operand(rhs, &vars, &mut builder)?;
                    let res = match op {
                        MirBinOp::Add => builder.ins().fadd(l, r),
                        MirBinOp::Sub => builder.ins().fsub(l, r),
                        MirBinOp::Mul => builder.ins().fmul(l, r),
                        MirBinOp::Div => builder.ins().fdiv(l, r),
                        other => return Err(err(format!("unsupported f32 binop `{other:?}`"))),
                    };
                    builder.def_var(vars[dst], res);
                }
                MirStmt::FBinOp { dst, op, lhs, rhs } => {
                    let l = eval_operand(lhs, &vars, &mut builder)?;
                    let r = eval_operand(rhs, &vars, &mut builder)?;
                    let res = match op {
                        MirBinOp::Add => builder.ins().fadd(l, r),
                        MirBinOp::Sub => builder.ins().fsub(l, r),
                        MirBinOp::Mul => builder.ins().fmul(l, r),
                        MirBinOp::Div => builder.ins().fdiv(l, r),
                        other => return Err(err(format!("unsupported f64 binop `{other:?}`"))),
                    };
                    builder.def_var(vars[dst], res);
                }
                MirStmt::IntToF32 { dst, val } => {
                    let i = eval_operand(val, &vars, &mut builder)?;
                    let f = builder.ins().fcvt_from_sint(types::F32, i);
                    builder.def_var(vars[dst], f);
                }
                MirStmt::UIntToF32 { dst, val } => {
                    let i = eval_operand(val, &vars, &mut builder)?;
                    let f = builder.ins().fcvt_from_uint(types::F32, i);
                    builder.def_var(vars[dst], f);
                }
                MirStmt::F32ToInt { dst, val } => {
                    let f = eval_operand(val, &vars, &mut builder)?;
                    let i = builder.ins().fcvt_to_sint(types::I64, f);
                    builder.def_var(vars[dst], i);
                }
                MirStmt::F32ToUInt { dst, val } => {
                    let f = eval_operand(val, &vars, &mut builder)?;
                    let i = builder.ins().fcvt_to_uint(types::I64, f);
                    builder.def_var(vars[dst], i);
                }
                MirStmt::IntToF64 { dst, val } => {
                    let i = eval_operand(val, &vars, &mut builder)?;
                    let f = builder.ins().fcvt_from_sint(types::F64, i);
                    builder.def_var(vars[dst], f);
                }
                MirStmt::UIntToF64 { dst, val } => {
                    let i = eval_operand(val, &vars, &mut builder)?;
                    let f = builder.ins().fcvt_from_uint(types::F64, i);
                    builder.def_var(vars[dst], f);
                }
                MirStmt::F64ToInt { dst, val } => {
                    let f = eval_operand(val, &vars, &mut builder)?;
                    let i = builder.ins().fcvt_to_sint(types::I64, f);
                    builder.def_var(vars[dst], i);
                }
                MirStmt::F64ToUInt { dst, val } => {
                    let f = eval_operand(val, &vars, &mut builder)?;
                    let i = builder.ins().fcvt_to_uint(types::I64, f);
                    builder.def_var(vars[dst], i);
                }
                MirStmt::F32ToF64 { dst, val } => {
                    let f = eval_operand(val, &vars, &mut builder)?;
                    let d = builder.ins().fpromote(types::F64, f);
                    builder.def_var(vars[dst], d);
                }
                MirStmt::F64ToF32 { dst, val } => {
                    let d = eval_operand(val, &vars, &mut builder)?;
                    let f = builder.ins().fdemote(types::F32, d);
                    builder.def_var(vars[dst], f);
                }
                MirStmt::BitcastF32ToI64 { dst, val } => {
                    let f = eval_operand(val, &vars, &mut builder)?;
                    let b32 = builder.ins().bitcast(types::I32, MemFlagsData::new(), f);
                    let bits = builder.ins().uextend(types::I64, b32);
                    builder.def_var(vars[dst], bits);
                }
                MirStmt::BitcastI64ToF32 { dst, val } => {
                    let i = eval_operand(val, &vars, &mut builder)?;
                    let b32 = builder.ins().ireduce(types::I32, i);
                    let f = builder.ins().bitcast(types::F32, MemFlagsData::new(), b32);
                    builder.def_var(vars[dst], f);
                }
                MirStmt::BitcastF64ToI64 { dst, val } => {
                    let f = eval_operand(val, &vars, &mut builder)?;
                    let bits = builder.ins().bitcast(types::I64, MemFlagsData::new(), f);
                    builder.def_var(vars[dst], bits);
                }
                MirStmt::BitcastI64ToF64 { dst, val } => {
                    let i = eval_operand(val, &vars, &mut builder)?;
                    let f = builder.ins().bitcast(types::F64, MemFlagsData::new(), i);
                    builder.def_var(vars[dst], f);
                }
                MirStmt::Cmp { dst, lhs, cmp, rhs } => {
                    let l = eval_operand(lhs, &vars, &mut builder)?;
                    let r = eval_operand(rhs, &vars, &mut builder)?;
                    let cc = to_int_cc(*cmp);
                    let b = builder.ins().icmp(cc, l, r);
                    let ext = builder.ins().uextend(types::I64, b);
                    builder.def_var(vars[dst], ext);
                }
                MirStmt::F32Cmp { dst, lhs, cmp, rhs } | MirStmt::FCmp { dst, lhs, cmp, rhs } => {
                    let l = eval_operand(lhs, &vars, &mut builder)?;
                    let r = eval_operand(rhs, &vars, &mut builder)?;
                    let cc = match cmp {
                        MirCmp::Eq => FloatCC::Equal,
                        MirCmp::Ne => FloatCC::NotEqual,
                        MirCmp::Lt => FloatCC::LessThan,
                        MirCmp::Le => FloatCC::LessThanOrEqual,
                        MirCmp::Gt => FloatCC::GreaterThan,
                        MirCmp::Ge => FloatCC::GreaterThanOrEqual,
                        MirCmp::ULt => unreachable!("ULt is integer-only"),
                    };
                    let b = builder.ins().fcmp(cc, l, r);
                    let ext = builder.ins().uextend(types::I64, b);
                    builder.def_var(vars[dst], ext);
                }
                MirStmt::StackAllocWords { dst, words } => {
                    let byte_size = stack_bytes(*words)?;
                    let ss = builder.create_sized_stack_slot(StackSlotData::new(
                        StackSlotKind::ExplicitSlot,
                        byte_size,
                        3,
                    ));
                    let addr = builder.ins().stack_addr(ptr_ty, ss, 0);
                    builder.def_var(vars[dst], addr);
                }
                MirStmt::PoolInit {
                    pool_dst,
                    buf_words,
                    cap_bytes,
                } => {
                    let hdr_ss = builder.create_sized_stack_slot(StackSlotData::new(
                        StackSlotKind::ExplicitSlot,
                        24,
                        3,
                    ));
                    let arena_bytes = stack_bytes(*buf_words)?;
                    let arena_ss = builder.create_sized_stack_slot(StackSlotData::new(
                        StackSlotKind::ExplicitSlot,
                        arena_bytes,
                        3,
                    ));
                    let hdr_ptr = builder.ins().stack_addr(ptr_ty, hdr_ss, 0);
                    let arena_ptr = builder.ins().stack_addr(ptr_ty, arena_ss, 0);
                    let cap_v = builder.ins().iconst(types::I64, *cap_bytes as i64);
                    let zero = builder.ins().iconst(types::I64, 0);
                    builder.ins().store(trusted_mem, arena_ptr, hdr_ptr, 0);
                    builder.ins().store(trusted_mem, cap_v, hdr_ptr, 8);
                    builder.ins().store(trusted_mem, zero, hdr_ptr, 16);
                    builder.def_var(vars[pool_dst], hdr_ptr);
                }
                MirStmt::LoadPtr { dst, base, idx } => {
                    let bptr = builder.use_var(vars[base]);
                    let i = eval_operand(idx, &vars, &mut builder)?;
                    let off = builder.ins().imul_imm_s(i, 8);
                    let addr = builder.ins().iadd(bptr, off);
                    let val = builder.ins().load(ptr_ty, trusted_mem, addr, 0);
                    builder.def_var(vars[dst], val);
                }
                MirStmt::StorePtr { base, idx, val } => {
                    let bptr = builder.use_var(vars[base]);
                    let i = eval_operand(idx, &vars, &mut builder)?;
                    let v = eval_operand_ptr(val, ptr_ty, &vars, &mut builder)?;
                    let off = builder.ins().imul_imm_s(i, 8);
                    let addr = builder.ins().iadd(bptr, off);
                    builder.ins().store(trusted_mem, v, addr, 0);
                }
                MirStmt::ThreadPair {
                    dst,
                    workers,
                    frames,
                    ..
                } => {
                    let rt =
                        module.declare_func_in_func(func_ids["trout_rt_thread_pair"], builder.func);
                    let mut args = Vec::new();
                    for (fn_name, frame) in workers.iter().zip(frames) {
                        let f = module.declare_func_in_func(func_ids[fn_name], builder.func);
                        args.push(builder.ins().func_addr(ptr_ty, f));
                        args.push(builder.use_var(vars[frame]));
                    }
                    let call = builder.ins().call(rt, &args);
                    let code = builder.inst_results(call)[0];
                    builder.def_var(vars[dst], code);
                }
                MirStmt::ExecutorSubmit {
                    dst,
                    exec_id,
                    slot_id,
                    worker_fn,
                    frame,
                } => {
                    let rt = module
                        .declare_func_in_func(func_ids["trout_rt_executor_submit"], builder.func);
                    let eid = eval_operand(exec_id, &vars, &mut builder)?;
                    let sid = eval_operand(slot_id, &vars, &mut builder)?;
                    let f = module.declare_func_in_func(func_ids[worker_fn], builder.func);
                    let fn_ptr = builder.ins().func_addr(ptr_ty, f);
                    let frame_ptr = builder.use_var(vars[frame]);
                    let call = builder.ins().call(rt, &[eid, sid, fn_ptr, frame_ptr]);
                    let code = builder.inst_results(call)[0];
                    builder.def_var(vars[dst], code);
                }
                MirStmt::Call { dst, callee, args } => {
                    let callee = callee.linkage();
                    let callee_id = *func_ids
                        .get(callee)
                        .ok_or_else(|| err(format!("unknown callee `{callee}`")))?;
                    let fref = module.declare_func_in_func(callee_id, builder.func);
                    let c_abi = c_abis.get(callee);
                    let mut val_args = Vec::with_capacity(args.len());
                    for (i, (op, ty)) in args.iter().enumerate() {
                        if let Some(cty) = c_abi.and_then(|abi| abi.params.get(i)) {
                            let v = eval_operand(op, &vars, &mut builder)?;
                            val_args.push(match cty.int_bits() {
                                Some(64) | None => v,
                                Some(bits) => {
                                    let narrow =
                                        types::Type::int(bits as u16).expect("C int width");
                                    if *cty == CAbiTy::Bool {
                                        // `icmp` already yields an `i8` of 0 or 1.
                                        builder.ins().icmp_imm_s(IntCC::NotEqual, v, 0)
                                    } else {
                                        builder.ins().ireduce(narrow, v)
                                    }
                                }
                            });
                            continue;
                        }
                        let v = match ty {
                            MirType::PtrI64
                            | MirType::PtrF64
                            | MirType::PoolPtr
                            | MirType::SliceResPtr => {
                                eval_operand_ptr(op, ptr_ty, &vars, &mut builder)?
                            }
                            _ => eval_operand(op, &vars, &mut builder)?,
                        };
                        val_args.push(v);
                    }
                    let inst = builder.ins().call(fref, &val_args);
                    if let Some(d) = dst {
                        let mut res = builder.inst_results(inst)[0];
                        if let Some(ret) = c_abi.map(|abi| abi.ret)
                            && let Some(bits) = ret.int_bits()
                            && bits < 64
                        {
                            res = if ret == CAbiTy::Bool {
                                let b = builder.ins().icmp_imm_s(IntCC::NotEqual, res, 0);
                                builder.ins().uextend(types::I64, b)
                            } else if ret.is_signed() {
                                builder.ins().sextend(types::I64, res)
                            } else {
                                builder.ins().uextend(types::I64, res)
                            };
                        }
                        builder.def_var(vars[d], res);
                    }
                }
                MirStmt::PrintI64 { val } => {
                    let fid = helpers
                        .print_i64
                        .ok_or_else(|| err("print_i64 helper not declared".into()))?;
                    let fref = module.declare_func_in_func(fid, builder.func);
                    let v = eval_operand(val, &vars, &mut builder)?;
                    builder.ins().call(fref, &[v]);
                }
                MirStmt::PrintF64 { val } => {
                    let fid = helpers
                        .print_f64
                        .ok_or_else(|| err("print_f64 helper not declared".into()))?;
                    let fref = module.declare_func_in_func(fid, builder.func);
                    let v = eval_operand(val, &vars, &mut builder)?;
                    builder.ins().call(fref, &[v]);
                }
                MirStmt::PtrOffset { dst, base, bytes } => {
                    let p = builder.use_var(vars[base]);
                    let off = eval_operand(bytes, &vars, &mut builder)?;
                    let v = builder.ins().iadd(p, off);
                    builder.def_var(vars[dst], v);
                }
                MirStmt::PtrNonNull { dst, ptr } => {
                    let p = eval_operand_ptr(ptr, ptr_ty, &vars, &mut builder)?;
                    let b = builder.ins().icmp_imm_s(IntCC::NotEqual, p, 0);
                    let v = builder.ins().uextend(types::I64, b);
                    builder.def_var(vars[dst], v);
                }
                MirStmt::ByteLiteral { dst, text } => {
                    let gv = module.declare_data_in_func(helpers.str_data[text], builder.func);
                    let ptr = builder.ins().symbol_value(ptr_ty, gv);
                    builder.def_var(vars[dst], ptr);
                }
                MirStmt::PrintStr { text } => {
                    let fid = helpers
                        .print_str
                        .ok_or_else(|| err("print_str helper not declared".into()))?;
                    let did = helpers.str_data[text];
                    let gv = module.declare_data_in_func(did, builder.func);
                    let ptr = builder.ins().symbol_value(ptr_ty, gv);
                    let fref = module.declare_func_in_func(fid, builder.func);
                    builder.ins().call(fref, &[ptr]);
                }
                MirStmt::PrintBytes { ptr, len } => {
                    let fid = helpers
                        .print_bytes
                        .ok_or_else(|| err("print_bytes helper not declared".into()))?;
                    let fref = module.declare_func_in_func(fid, builder.func);
                    let p = eval_operand_ptr(ptr, ptr_ty, &vars, &mut builder)?;
                    let n = eval_operand(len, &vars, &mut builder)?;
                    builder.ins().call(fref, &[p, n]);
                }
                MirStmt::Trap { code } => {
                    let fid = helpers
                        .trap
                        .ok_or_else(|| err("trap helper not declared".into()))?;
                    let fref = module.declare_func_in_func(fid, builder.func);
                    let c = builder.ins().iconst(types::I64, *code);
                    builder.ins().call(fref, &[c]);
                }
                MirStmt::LayoutOfI64 { dst, len } => {
                    let n = eval_operand(len, &vars, &mut builder)?;
                    let bytes = builder.ins().imul_imm_s(n, 8);
                    let total = builder.ins().iadd_imm_s(bytes, 7 + pool_overhead as i64);
                    builder.def_var(vars[dst], total);
                }
                MirStmt::PoolRemaining { dst, pool } => {
                    let p_ptr = builder.use_var(vars[pool]);
                    let cap = builder.ins().load(types::I64, trusted_mem, p_ptr, 8);
                    let used = builder.ins().load(types::I64, trusted_mem, p_ptr, 16);
                    let rem = builder.ins().isub(cap, used);
                    builder.def_var(vars[dst], rem);
                }
                MirStmt::PoolAllocU8 {
                    pool,
                    len,
                    dst_ok,
                    dst_ptr,
                    ..
                }
                | MirStmt::PoolAllocI64 {
                    pool,
                    len,
                    dst_ok,
                    dst_ptr,
                    ..
                }
                | MirStmt::PoolAllocF64 {
                    pool,
                    len,
                    dst_ok,
                    dst_ptr,
                    ..
                } => {
                    let p_ptr = builder.use_var(vars[pool]);
                    let n = eval_operand(len, &vars, &mut builder)?;
                    let stride = if matches!(stmt, MirStmt::PoolAllocU8 { .. }) {
                        1
                    } else {
                        8
                    };
                    let overhead = pool_overhead as i64 + stride - 1;
                    let max_len = (i64::MAX - overhead) / stride;
                    let valid =
                        builder
                            .ins()
                            .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, n, max_len);
                    let bytes = builder.ins().imul_imm_s(n, stride);
                    let needed = builder.ins().iadd_imm_s(bytes, overhead);
                    let base = builder.ins().load(ptr_ty, trusted_mem, p_ptr, 0);
                    let cap = builder.ins().load(types::I64, trusted_mem, p_ptr, 8);
                    let used = builder.ins().load(types::I64, trusted_mem, p_ptr, 16);
                    let rem = builder.ins().isub(cap, used);

                    let ok_bb = builder.create_block();
                    let fail_bb = builder.create_block();
                    let cont_bb = builder.create_block();

                    let has_room = builder
                        .ins()
                        .icmp(IntCC::SignedGreaterThanOrEqual, rem, needed);
                    let fits = builder.ins().band(valid, has_room);
                    builder.ins().brif(fits, ok_bb, &[], fail_bb, &[]);

                    builder.switch_to_block(ok_bb);
                    let raw_addr = builder.ins().iadd(base, used);
                    let plus7 = builder.ins().iadd_imm_s(raw_addr, stride - 1);
                    let aligned = builder.ins().band_imm_s(plus7, -stride);
                    let new_used = builder.ins().iadd(used, needed);
                    builder.ins().store(trusted_mem, new_used, p_ptr, 16);
                    let one = builder.ins().iconst(types::I64, 1);
                    builder.def_var(vars[dst_ok], one);
                    builder.def_var(vars[dst_ptr], aligned);
                    builder.ins().jump(cont_bb, &[]);

                    builder.switch_to_block(fail_bb);
                    let zero = builder.ins().iconst(types::I64, 0);
                    let null_ptr = builder.ins().iconst(ptr_ty, 0);
                    builder.def_var(vars[dst_ok], zero);
                    builder.def_var(vars[dst_ptr], null_ptr);
                    builder.ins().jump(cont_bb, &[]);

                    builder.switch_to_block(cont_bb);
                }
                MirStmt::LoadU8 { dst, base, idx } => {
                    let p = builder.use_var(vars[base]);
                    let i = eval_operand(idx, &vars, &mut builder)?;
                    let addr = builder.ins().iadd(p, i);
                    let byte = builder.ins().uload8(types::I64, trusted_mem, addr, 0);
                    builder.def_var(vars[dst], byte);
                }
                MirStmt::StoreU8 { base, idx, val } => {
                    let p = builder.use_var(vars[base]);
                    let i = eval_operand(idx, &vars, &mut builder)?;
                    let v = eval_operand(val, &vars, &mut builder)?;
                    let addr = builder.ins().iadd(p, i);
                    builder.ins().istore8(trusted_mem, v, addr, 0);
                }
                MirStmt::LoadI64 { dst, base, idx, .. } => {
                    let bptr = builder.use_var(vars[base]);
                    let i = eval_operand(idx, &vars, &mut builder)?;
                    let off = builder.ins().imul_imm_s(i, 8);
                    let addr = builder.ins().iadd(bptr, off);
                    let val = builder.ins().load(types::I64, trusted_mem, addr, 0);
                    builder.def_var(vars[dst], val);
                }
                MirStmt::StoreI64 { base, idx, val, .. } => {
                    let bptr = builder.use_var(vars[base]);
                    let i = eval_operand(idx, &vars, &mut builder)?;
                    let v = eval_operand(val, &vars, &mut builder)?;
                    let off = builder.ins().imul_imm_s(i, 8);
                    let addr = builder.ins().iadd(bptr, off);
                    builder.ins().store(trusted_mem, v, addr, 0);
                }
                MirStmt::LoadF64 { dst, base, idx, .. } => {
                    let bptr = builder.use_var(vars[base]);
                    let i = eval_operand(idx, &vars, &mut builder)?;
                    let off = builder.ins().imul_imm_s(i, 8);
                    let addr = builder.ins().iadd(bptr, off);
                    let val = builder.ins().load(types::F64, trusted_mem, addr, 0);
                    builder.def_var(vars[dst], val);
                }
                MirStmt::StoreF64 { base, idx, val, .. } => {
                    let bptr = builder.use_var(vars[base]);
                    let i = eval_operand(idx, &vars, &mut builder)?;
                    let v = eval_operand(val, &vars, &mut builder)?;
                    let off = builder.ins().imul_imm_s(i, 8);
                    let addr = builder.ins().iadd(bptr, off);
                    builder.ins().store(trusted_mem, v, addr, 0);
                }
                MirStmt::WriteSliceRes {
                    out_res,
                    ok,
                    ptr,
                    len,
                } => {
                    let rptr = builder.use_var(vars[out_res]);
                    let v_ok = eval_operand(ok, &vars, &mut builder)?;
                    let v_ptr = eval_operand_ptr(ptr, ptr_ty, &vars, &mut builder)?;
                    let v_len = eval_operand(len, &vars, &mut builder)?;
                    builder.ins().store(trusted_mem, v_ok, rptr, 0);
                    builder.ins().store(trusted_mem, v_ptr, rptr, 8);
                    builder.ins().store(trusted_mem, v_len, rptr, 16);
                }
                MirStmt::CallSliceFn {
                    callee,
                    xs_ptr,
                    xs_len,
                    pool,
                    out_res,
                } => {
                    let callee = callee.linkage();
                    let callee_id = *func_ids
                        .get(callee)
                        .ok_or_else(|| err(format!("unknown callee `{callee}`")))?;
                    let fref = module.declare_func_in_func(callee_id, builder.func);
                    let a0 = builder.use_var(vars[xs_ptr]);
                    let a1 = eval_operand(xs_len, &vars, &mut builder)?;
                    let a2 = builder.use_var(vars[pool]);
                    let a3 = builder.use_var(vars[out_res]);
                    builder.ins().call(fref, &[a0, a1, a2, a3]);
                }
            }
        }

        match &blk.term {
            MirTerminator::Jump(target) => {
                builder.ins().jump(block_map[target], &[]);
            }
            MirTerminator::BranchCmp {
                lhs,
                cmp,
                rhs,
                then_bb,
                else_bb,
            } => {
                let l = eval_operand(lhs, &vars, &mut builder)?;
                let r = eval_operand(rhs, &vars, &mut builder)?;
                let cond = builder.ins().icmp(to_int_cc(*cmp), l, r);
                builder
                    .ins()
                    .brif(cond, block_map[then_bb], &[], block_map[else_bb], &[]);
            }
            MirTerminator::Return => {
                builder.ins().return_(&[]);
            }
            MirTerminator::ReturnVal(op) => {
                let v = eval_operand(op, &vars, &mut builder)?;
                builder.ins().return_(&[v]);
            }
        }
    }

    builder.seal_all_blocks();
    builder.finalize(target_cfg);
    Ok(())
}

fn to_int_cc(cmp: MirCmp) -> IntCC {
    match cmp {
        MirCmp::Eq => IntCC::Equal,
        MirCmp::Ne => IntCC::NotEqual,
        MirCmp::Lt => IntCC::SignedLessThan,
        MirCmp::Le => IntCC::SignedLessThanOrEqual,
        MirCmp::Gt => IntCC::SignedGreaterThan,
        MirCmp::Ge => IntCC::SignedGreaterThanOrEqual,
        MirCmp::ULt => IntCC::UnsignedLessThan,
    }
}

fn eval_operand(
    op: &MirOperand,
    vars: &BTreeMap<String, Variable>,
    builder: &mut FunctionBuilder<'_>,
) -> Result<cranelift_codegen::ir::Value, CraneliftError> {
    match op {
        MirOperand::ConstI64(n) => Ok(builder.ins().iconst(types::I64, *n)),
        MirOperand::ConstF32(bits) => Ok(builder.ins().f32const(f32::from_bits(*bits))),
        MirOperand::ConstF64(bits) => Ok(builder.ins().f64const(f64::from_bits(*bits))),
        MirOperand::Local(name) => vars
            .get(name)
            .map(|&v| builder.use_var(v))
            .ok_or_else(|| err(format!("unknown MIR local `{name}`"))),
    }
}

fn eval_operand_ptr(
    op: &MirOperand,
    ptr_ty: types::Type,
    vars: &BTreeMap<String, Variable>,
    builder: &mut FunctionBuilder<'_>,
) -> Result<cranelift_codegen::ir::Value, CraneliftError> {
    match op {
        MirOperand::ConstI64(n) => Ok(builder.ins().iconst(ptr_ty, *n)),
        MirOperand::ConstF32(_) => Err(err("cannot use f32 constant as pointer".into())),
        MirOperand::ConstF64(_) => Err(err("cannot use f64 constant as pointer".into())),
        MirOperand::Local(name) => vars
            .get(name)
            .map(|&v| builder.use_var(v))
            .ok_or_else(|| err(format!("unknown MIR ptr local `{name}`"))),
    }
}

fn stack_bytes(words: u64) -> Result<u32, CraneliftError> {
    u32::try_from(words.max(1))
        .ok()
        .and_then(|n| n.checked_mul(8))
        .ok_or_else(|| err("native stack slot too large".into()))
}

fn err(message: String) -> CraneliftError {
    CraneliftError { message }
}
