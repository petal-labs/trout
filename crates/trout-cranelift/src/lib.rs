//! Fast Development Backend (`trout-cranelift`): lowers shared `trout-mir` to native
//! host machine code (`.o`) via Cranelift with zero `unsafe` code.

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{AbiParam, InstBuilder, MemFlagsData, types};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_module::{FuncId, Linkage, Module};
use cranelift_object::{ObjectBuilder, ObjectModule};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use trout_mir::{MirBinOp, MirCmp, MirFn, MirModule, MirOperand, MirStmt, MirTerminator};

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

/// Compiles a shared `MirModule` into a native host `.o` object file via Cranelift.
pub fn compile_mir_to_object(mir: &MirModule) -> Result<CraneliftArtifact, CraneliftError> {
    let start = Instant::now();

    let mut flag_builder = settings::builder();
    flag_builder
        .set("opt_level", "speed")
        .map_err(|e| err(format!("failed setting opt_level: {e}")))?;
    flag_builder
        .set("is_pic", "true")
        .map_err(|e| err(format!("failed setting is_pic: {e}")))?;

    let isa_builder =
        cranelift_native::builder().map_err(|msg| err(format!("unsupported host ISA: {msg}")))?;
    let isa = isa_builder
        .finish(settings::Flags::new(flag_builder))
        .map_err(|e| err(format!("failed building host ISA: {e}")))?;

    let obj_builder = ObjectBuilder::new(
        isa,
        mir.name.clone(),
        cranelift_module::default_libcall_names(),
    )
    .map_err(|e| err(format!("ObjectBuilder failed: {e}")))?;
    let mut module = ObjectModule::new(obj_builder);

    let target_cfg = module.target_config();
    let ptr_ty = target_cfg.pointer_type();
    let mut func_ids: BTreeMap<String, FuncId> = BTreeMap::new();

    // Pass 1: Declare all functions in the module so intra-module calls resolve cleanly.
    for mfn in &mir.functions {
        let mut sig = module.make_signature();
        // Flat ABI: (xs_ptr: ptr, xs_len: i64, pool: ptr, out_res: ptr) -> void
        sig.params.push(AbiParam::new(ptr_ty));
        sig.params.push(AbiParam::new(types::I64));
        sig.params.push(AbiParam::new(ptr_ty));
        sig.params.push(AbiParam::new(ptr_ty));
        let id = module
            .declare_function(&mfn.export_name, Linkage::Export, &sig)
            .map_err(|e| {
                err(format!(
                    "declare_function `{}` failed: {e}",
                    mfn.export_name
                ))
            })?;
        func_ids.insert(mfn.export_name.clone(), id);
    }

    let mut ctx = module.make_context();
    let mut fb_ctx = FunctionBuilderContext::new();
    let mut clif_ir = String::new();

    // Pass 2: Lower each MirFn to Cranelift CLIF IR and compile to machine code.
    for mfn in &mir.functions {
        let id = func_ids[&mfn.export_name];
        module.clear_context(&mut ctx);
        ctx.func.signature = module.make_signature();
        ctx.func.signature.params.push(AbiParam::new(ptr_ty));
        ctx.func.signature.params.push(AbiParam::new(types::I64));
        ctx.func.signature.params.push(AbiParam::new(ptr_ty));
        ctx.func.signature.params.push(AbiParam::new(ptr_ty));

        lower_fn_to_clif(
            mfn,
            mir.pool_slice_overhead,
            target_cfg,
            &func_ids,
            &mut module,
            &mut ctx,
            &mut fb_ctx,
        )?;
        clif_ir.push_str(&format!("; --- {} ---\n{}\n", mfn.export_name, ctx.func));

        module
            .define_function(id, &mut ctx)
            .map_err(|e| err(format!("define_function `{}` failed: {e}", mfn.export_name)))?;
    }

    let product = module.finish();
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
    module: &mut ObjectModule,
    ctx: &mut cranelift_codegen::Context,
    fb_ctx: &mut FunctionBuilderContext,
) -> Result<(), CraneliftError> {
    let ptr_ty = target_cfg.pointer_type();
    let mut builder = FunctionBuilder::new(&mut ctx.func, fb_ctx);
    let trusted_mem = MemFlagsData::trusted();

    // Create all Cranelift blocks up front
    let mut block_map = BTreeMap::new();
    for blk in &mfn.blocks {
        let bb = builder.create_block();
        block_map.insert(blk.label.clone(), bb);
    }

    // Declare Cranelift variables for parameters and locals (all i64 / ptr_ty on 64-bit)
    let mut vars: BTreeMap<String, Variable> = BTreeMap::new();
    let mut alloc_var = |name: &str, ty: types::Type, b: &mut FunctionBuilder<'_>| {
        let v = b.declare_var(ty);
        vars.insert(name.to_string(), v);
        v
    };

    let v_xs_ptr = alloc_var("xs_ptr", ptr_ty, &mut builder);
    let v_xs_len = alloc_var("xs_len", types::I64, &mut builder);
    let v_pool = alloc_var("pool", ptr_ty, &mut builder);
    let v_out_res = alloc_var("out_res", ptr_ty, &mut builder);

    for (lname, lty) in &mfn.locals {
        let cty = match lty {
            trout_mir::MirType::PtrI64
            | trout_mir::MirType::PoolPtr
            | trout_mir::MirType::SliceResPtr => ptr_ty,
            _ => types::I64,
        };
        alloc_var(lname, cty, &mut builder);
    }

    // Bind entry block parameters
    let entry_bb = block_map[&mfn.blocks[0].label];
    builder.append_block_params_for_function_params(entry_bb);
    builder.switch_to_block(entry_bb);
    let params = builder.block_params(entry_bb).to_vec();
    builder.def_var(v_xs_ptr, params[0]);
    builder.def_var(v_xs_len, params[1]);
    builder.def_var(v_pool, params[2]);
    builder.def_var(v_out_res, params[3]);

    // Lower each MIR block
    for (idx, blk) in mfn.blocks.iter().enumerate() {
        if idx > 0 {
            let bb = block_map[&blk.label];
            builder.switch_to_block(bb);
        }

        for stmt in &blk.stmts {
            match stmt {
                MirStmt::ProvenAssume { .. } => {
                    // Cranelift dev backend ignores optimization assumptions for speed.
                }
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
                        MirBinOp::Div => builder.ins().sdiv(l, r),
                    };
                    builder.def_var(vars[dst], res);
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
                MirStmt::PoolAllocI64 {
                    pool,
                    len,
                    dst_ok,
                    dst_ptr,
                    ..
                } => {
                    let p_ptr = builder.use_var(vars[pool]);
                    let n = eval_operand(len, &vars, &mut builder)?;
                    let needed = {
                        let b = builder.ins().imul_imm_s(n, 8);
                        builder.ins().iadd_imm_s(b, 7 + pool_overhead as i64)
                    };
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
                    builder.ins().brif(has_room, ok_bb, &[], fail_bb, &[]);

                    builder.switch_to_block(ok_bb);
                    let raw_addr = builder.ins().iadd(base, used);
                    let plus7 = builder.ins().iadd_imm_s(raw_addr, 7);
                    let aligned = builder.ins().band_imm_s(plus7, !7i64);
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
                let cc = match cmp {
                    MirCmp::Eq => IntCC::Equal,
                    MirCmp::Ne => IntCC::NotEqual,
                    MirCmp::Lt => IntCC::SignedLessThan,
                    MirCmp::Le => IntCC::SignedLessThanOrEqual,
                    MirCmp::Gt => IntCC::SignedGreaterThan,
                    MirCmp::Ge => IntCC::SignedGreaterThanOrEqual,
                };
                let cond = builder.ins().icmp(cc, l, r);
                builder
                    .ins()
                    .brif(cond, block_map[then_bb], &[], block_map[else_bb], &[]);
            }
            MirTerminator::Return => {
                builder.ins().return_(&[]);
            }
        }
    }

    builder.seal_all_blocks();
    builder.finalize(target_cfg);
    Ok(())
}

fn eval_operand(
    op: &MirOperand,
    vars: &BTreeMap<String, Variable>,
    builder: &mut FunctionBuilder<'_>,
) -> Result<cranelift_codegen::ir::Value, CraneliftError> {
    match op {
        MirOperand::ConstI64(n) => Ok(builder.ins().iconst(types::I64, *n)),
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
        MirOperand::Local(name) => vars
            .get(name)
            .map(|&v| builder.use_var(v))
            .ok_or_else(|| err(format!("unknown MIR ptr local `{name}`"))),
    }
}

fn err(message: String) -> CraneliftError {
    CraneliftError { message }
}
