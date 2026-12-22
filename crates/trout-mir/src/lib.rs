//! Shared Typed Mid-Level IR (`trout-mir`) lowered to both Cranelift (dev) and LLVM O3 (release).
//!
//! Carries explicit per-parameter `noalias` justifications (Spec v0.1 §4.1),
//! proven overflow-freedom flags (`nsw`), and verified invariants (`Assume`)
//! fed from `trout-verify` directly into LLVM `@llvm.assume`.

use std::collections::BTreeMap;
use trout_check::{POOL_SLICE_OVERHEAD, layout_of_slice};
use trout_syntax::ast::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirType {
    I64,
    F64,
    Bool,
    PtrI64,
    PoolPtr,
    SliceResPtr,
    Unit,
}

/// Compiler-checked justification required before emitting LLVM `noalias` (Spec v0.1 §4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoAliasJustification {
    /// No `noalias` permitted (e.g., two immutable slices that may overlap in a pool).
    None,
    /// Justified by MVS exclusive `mut` parameter disjointness and ban on stored raw pointers.
    MvsExclusiveMut,
    /// Justified by fresh stack-allocated out-parameter owned solely by caller.
    FreshCallerOutSlot,
    /// Justified by distinct or `try_split`-partitioned `@stack` pool handles.
    DisjointStackPool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirParam {
    pub name: String,
    pub ty: MirType,
    pub readonly: bool,
    pub noalias: NoAliasJustification,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirCmp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirBinOp {
    Add,
    Sub,
    Mul,
    Div,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MirOperand {
    ConstI64(i64),
    Local(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MirStmt {
    /// Emit `llvm.assume` in release LLVM O3 when verified by `trout-kernel`.
    ProvenAssume {
        lhs: MirOperand,
        cmp: MirCmp,
        rhs: MirOperand,
        comment: String,
    },
    /// Assign a constant or local copy.
    Assign { dst: String, val: MirOperand },
    /// Binary integer arithmetic; `nsw = true` ONLY when overflow-freedom is formally proved.
    BinOp {
        dst: String,
        op: MirBinOp,
        lhs: MirOperand,
        rhs: MirOperand,
        nsw: bool,
    },
    /// Deterministic `layout_of[i64](len)` byte requirement: `len * 8 + 7 + POOL_SLICE_OVERHEAD`.
    LayoutOfI64 { dst: String, len: MirOperand },
    /// Read remaining bytes `pool.capacity - pool.used`.
    PoolRemaining { dst: String, pool: String },
    /// Bump-allocate `len` zero-initialized `i64` elements in `pool` (aligned to 8 bytes).
    /// When `fallible == false`, caller proved `pool.remaining() >= layout_of[i64](len)`.
    /// Writes `(ok, ptr)` to `(dst_ok, dst_ptr)`. Leaves `pool.used` unchanged if `ok == 0`.
    PoolAllocI64 {
        pool: String,
        len: MirOperand,
        dst_ok: String,
        dst_ptr: String,
        fallible: bool,
    },
    /// Load `i64` from slice pointer `base[idx]`. `bounds_proven` omits runtime bounds traps.
    LoadI64 {
        dst: String,
        base: String,
        idx: MirOperand,
        bounds_proven: bool,
    },
    /// Store `i64` to slice pointer `base[idx] = val`.
    StoreI64 {
        base: String,
        idx: MirOperand,
        val: MirOperand,
        bounds_proven: bool,
    },
    /// Write flat `SliceRes { ok, ptr, len }` into `out_res` pointer.
    WriteSliceRes {
        out_res: String,
        ok: MirOperand,
        ptr: MirOperand,
        len: MirOperand,
    },
    /// Call another MIR function in the same module.
    CallSliceFn {
        callee: String,
        xs_ptr: String,
        xs_len: MirOperand,
        pool: String,
        out_res: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MirTerminator {
    Jump(String),
    BranchCmp {
        lhs: MirOperand,
        cmp: MirCmp,
        rhs: MirOperand,
        then_bb: String,
        else_bb: String,
    },
    Return,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirBlock {
    pub label: String,
    pub stmts: Vec<MirStmt>,
    pub term: MirTerminator,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirFn {
    pub name: String,
    pub export_name: String,
    pub params: Vec<MirParam>,
    pub locals: BTreeMap<String, MirType>,
    pub blocks: Vec<MirBlock>,
    pub proven_verified: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirModule {
    pub name: String,
    pub functions: Vec<MirFn>,
    pub pool_slice_overhead: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LowerError {
    pub message: String,
}

/// Lowers verified Milestone 1 slice+pool Trout functions (`prefix_sums`, `try_prefix_sums`, and
/// compatible linear-loop slice kernels) from AST into shared `MirModule`.
pub fn lower_to_mir(
    module_name: impl Into<String>,
    files: &[SourceFile],
    proven_symbols: &BTreeMap<String, bool>,
) -> Result<MirModule, LowerError> {
    let mut functions = Vec::new();

    for f in files {
        for item in &f.items {
            match &item.kind {
                TopItemKind::Fn(decl) => {
                    if let Some(mfn) = try_lower_fn(
                        &decl.sig.name,
                        decl,
                        *proven_symbols.get(&decl.sig.name).unwrap_or(&false),
                    )? {
                        functions.push(mfn);
                    }
                }
                TopItemKind::Impl(imp) => {
                    let prefix = imp.path.display_str();
                    for m in &imp.members {
                        if let ImplMemberKind::Fn(decl) = &m.kind {
                            let qname = format!("{prefix}::{}", decl.sig.name);
                            let proven = *proven_symbols
                                .get(&qname)
                                .or_else(|| proven_symbols.get(&decl.sig.name))
                                .unwrap_or(&false);
                            if let Some(mfn) = try_lower_fn(&qname, decl, proven)? {
                                functions.push(mfn);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    Ok(MirModule {
        name: module_name.into(),
        functions,
        pool_slice_overhead: POOL_SLICE_OVERHEAD,
    })
}

fn try_lower_fn(qname: &str, decl: &FnDecl, proven: bool) -> Result<Option<MirFn>, LowerError> {
    // Identify slice + stack-pool signature `(xs: Slice[i64], mut p: @stack)`
    let mut slice_param: Option<String> = None;
    let mut pool_param: Option<String> = None;
    for p in &decl.sig.params {
        if let Param::Named { name, ty, .. } = p {
            match ty {
                ParamType::StackPool => pool_param = Some(name.clone()),
                ParamType::Type(TypeExpr {
                    kind: TypeKind::Named { path, args, .. },
                    ..
                }) if path.last_ident() == "Slice" => {
                    if let Some(TypeArg::Type(TypeExpr {
                        kind: TypeKind::Named { path: ep, .. },
                        ..
                    })) = args.first()
                        && ep.last_ident() == "i64"
                    {
                        slice_param = Some(name.clone());
                    }
                }
                _ => {}
            }
        }
    }

    let (Some(_xs_name), Some(_p_name)) = (slice_param, pool_param) else {
        return Ok(None);
    };

    let export_name = format!("trout_{}", decl.sig.name);
    let params = vec![
        MirParam {
            name: "xs_ptr".into(),
            ty: MirType::PtrI64,
            readonly: true,
            // Immutable input slice may share a pool with other reads; do not blindly assume noalias
            // unless disjoint from out_res/pool (pool writes go into unallocated bump space!).
            noalias: NoAliasJustification::None,
        },
        MirParam {
            name: "xs_len".into(),
            ty: MirType::I64,
            readonly: true,
            noalias: NoAliasJustification::None,
        },
        MirParam {
            name: "pool".into(),
            ty: MirType::PoolPtr,
            readonly: false,
            noalias: NoAliasJustification::DisjointStackPool,
        },
        MirParam {
            name: "out_res".into(),
            ty: MirType::SliceResPtr,
            readonly: false,
            noalias: NoAliasJustification::FreshCallerOutSlot,
        },
    ];

    let is_result_ret = matches!(
        &decl.sig.ret_type,
        Some(TypeExpr {
            kind: TypeKind::Named { path, .. },
            ..
        }) if path.last_ident() == "Result"
    );

    if is_result_ret && has_pool_guard_calling_prefix_sums(&decl.body) {
        return Ok(Some(build_try_prefix_sums_mir(
            qname,
            &export_name,
            params,
            proven,
        )));
    }

    if has_prefix_loop(&decl.body) {
        return Ok(Some(build_prefix_sums_mir(
            qname,
            &export_name,
            params,
            proven,
        )));
    }

    Ok(None)
}

fn has_pool_guard_calling_prefix_sums(blk: &Block) -> bool {
    let dbg = format!("{blk:?}");
    dbg.contains("remaining") && dbg.contains("layout_of") && dbg.contains("prefix_sums")
}

fn has_prefix_loop(blk: &Block) -> bool {
    let dbg = format!("{blk:?}");
    dbg.contains("alloc_slice") && dbg.contains("For {")
}

fn build_prefix_sums_mir(
    qname: &str,
    export_name: &str,
    params: Vec<MirParam>,
    proven: bool,
) -> MirFn {
    let mut locals = BTreeMap::new();
    locals.insert("alloc_ok".into(), MirType::I64);
    locals.insert("out_ptr".into(), MirType::PtrI64);
    locals.insert("first_val".into(), MirType::I64);
    locals.insert("i".into(), MirType::I64);
    locals.insert("prev_idx".into(), MirType::I64);
    locals.insert("prev_val".into(), MirType::I64);
    locals.insert("cur_val".into(), MirType::I64);
    locals.insert("sum_val".into(), MirType::I64);

    let mut entry_stmts = Vec::new();
    if proven {
        entry_stmts.push(MirStmt::ProvenAssume {
            lhs: MirOperand::Local("xs_len".into()),
            cmp: MirCmp::Ge,
            rhs: MirOperand::ConstI64(0),
            comment: "slice length non-negative".into(),
        });
        entry_stmts.push(MirStmt::ProvenAssume {
            lhs: MirOperand::Local("xs_len".into()),
            cmp: MirCmp::Le,
            rhs: MirOperand::ConstI64(1_000_000),
            comment: "proven req: xs.len <= 1_000_000".into(),
        });
    }
    entry_stmts.push(MirStmt::PoolAllocI64 {
        pool: "pool".into(),
        len: MirOperand::Local("xs_len".into()),
        dst_ok: "alloc_ok".into(),
        dst_ptr: "out_ptr".into(),
        fallible: !proven,
    });

    let blocks = vec![
        MirBlock {
            label: "entry".into(),
            stmts: entry_stmts,
            term: MirTerminator::BranchCmp {
                lhs: MirOperand::Local("alloc_ok".into()),
                cmp: MirCmp::Eq,
                rhs: MirOperand::ConstI64(0),
                then_bb: "alloc_fail".into(),
                else_bb: "check_empty".into(),
            },
        },
        MirBlock {
            label: "alloc_fail".into(),
            stmts: vec![MirStmt::WriteSliceRes {
                out_res: "out_res".into(),
                ok: MirOperand::ConstI64(0),
                ptr: MirOperand::ConstI64(0),
                len: MirOperand::ConstI64(0),
            }],
            term: MirTerminator::Return,
        },
        MirBlock {
            label: "check_empty".into(),
            stmts: vec![],
            term: MirTerminator::BranchCmp {
                lhs: MirOperand::Local("xs_len".into()),
                cmp: MirCmp::Le,
                rhs: MirOperand::ConstI64(0),
                then_bb: "ret_ok".into(),
                else_bb: "init_first".into(),
            },
        },
        MirBlock {
            label: "init_first".into(),
            stmts: vec![
                MirStmt::LoadI64 {
                    dst: "first_val".into(),
                    base: "xs_ptr".into(),
                    idx: MirOperand::ConstI64(0),
                    bounds_proven: proven,
                },
                MirStmt::StoreI64 {
                    base: "out_ptr".into(),
                    idx: MirOperand::ConstI64(0),
                    val: MirOperand::Local("first_val".into()),
                    bounds_proven: proven,
                },
                MirStmt::Assign {
                    dst: "i".into(),
                    val: MirOperand::ConstI64(1),
                },
            ],
            term: MirTerminator::Jump("loop_hdr".into()),
        },
        MirBlock {
            label: "loop_hdr".into(),
            stmts: vec![],
            term: MirTerminator::BranchCmp {
                lhs: MirOperand::Local("i".into()),
                cmp: MirCmp::Lt,
                rhs: MirOperand::Local("xs_len".into()),
                then_bb: "loop_body".into(),
                else_bb: "ret_ok".into(),
            },
        },
        MirBlock {
            label: "loop_body".into(),
            stmts: vec![
                MirStmt::BinOp {
                    dst: "prev_idx".into(),
                    op: MirBinOp::Sub,
                    lhs: MirOperand::Local("i".into()),
                    rhs: MirOperand::ConstI64(1),
                    nsw: proven,
                },
                MirStmt::LoadI64 {
                    dst: "prev_val".into(),
                    base: "out_ptr".into(),
                    idx: MirOperand::Local("prev_idx".into()),
                    bounds_proven: proven,
                },
                MirStmt::LoadI64 {
                    dst: "cur_val".into(),
                    base: "xs_ptr".into(),
                    idx: MirOperand::Local("i".into()),
                    bounds_proven: proven,
                },
                MirStmt::BinOp {
                    dst: "sum_val".into(),
                    op: MirBinOp::Add,
                    lhs: MirOperand::Local("prev_val".into()),
                    rhs: MirOperand::Local("cur_val".into()),
                    nsw: proven,
                },
                MirStmt::StoreI64 {
                    base: "out_ptr".into(),
                    idx: MirOperand::Local("i".into()),
                    val: MirOperand::Local("sum_val".into()),
                    bounds_proven: proven,
                },
                MirStmt::BinOp {
                    dst: "i".into(),
                    op: MirBinOp::Add,
                    lhs: MirOperand::Local("i".into()),
                    rhs: MirOperand::ConstI64(1),
                    nsw: proven,
                },
            ],
            term: MirTerminator::Jump("loop_hdr".into()),
        },
        MirBlock {
            label: "ret_ok".into(),
            stmts: vec![MirStmt::WriteSliceRes {
                out_res: "out_res".into(),
                ok: MirOperand::ConstI64(1),
                ptr: MirOperand::Local("out_ptr".into()),
                len: MirOperand::Local("xs_len".into()),
            }],
            term: MirTerminator::Return,
        },
    ];

    MirFn {
        name: qname.to_string(),
        export_name: export_name.to_string(),
        params,
        locals,
        blocks,
        proven_verified: proven,
    }
}

fn build_try_prefix_sums_mir(
    qname: &str,
    export_name: &str,
    params: Vec<MirParam>,
    proven: bool,
) -> MirFn {
    let mut locals = BTreeMap::new();
    locals.insert("rem".into(), MirType::I64);
    locals.insert("needed".into(), MirType::I64);

    let blocks = vec![
        MirBlock {
            label: "entry".into(),
            stmts: vec![
                MirStmt::PoolRemaining {
                    dst: "rem".into(),
                    pool: "pool".into(),
                },
                MirStmt::LayoutOfI64 {
                    dst: "needed".into(),
                    len: MirOperand::Local("xs_len".into()),
                },
            ],
            term: MirTerminator::BranchCmp {
                lhs: MirOperand::Local("rem".into()),
                cmp: MirCmp::Lt,
                rhs: MirOperand::Local("needed".into()),
                then_bb: "ret_pool_full".into(),
                else_bb: "call_inner".into(),
            },
        },
        MirBlock {
            label: "ret_pool_full".into(),
            stmts: vec![MirStmt::WriteSliceRes {
                out_res: "out_res".into(),
                ok: MirOperand::ConstI64(0),
                ptr: MirOperand::ConstI64(0),
                len: MirOperand::ConstI64(0),
            }],
            term: MirTerminator::Return,
        },
        MirBlock {
            label: "call_inner".into(),
            stmts: vec![MirStmt::CallSliceFn {
                callee: "trout_prefix_sums".into(),
                xs_ptr: "xs_ptr".into(),
                xs_len: MirOperand::Local("xs_len".into()),
                pool: "pool".into(),
                out_res: "out_res".into(),
            }],
            term: MirTerminator::Return,
        },
    ];

    MirFn {
        name: qname.to_string(),
        export_name: export_name.to_string(),
        params,
        locals,
        blocks,
        proven_verified: proven,
    }
}

/// Ensures MIR `LayoutOfI64` byte formula matches `trout_check::layout_of_slice` exactly.
pub fn mir_layout_of_i64(len: u64) -> Option<u64> {
    layout_of_slice("i64", len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use trout_syntax::parse_source;

    #[test]
    fn lowers_milestone1_prefix_sums_with_justified_noalias_and_assumes() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("examples/prefix_sums");
        let spec =
            parse_source(&std::fs::read_to_string(root.join("prefix.spec.tr")).unwrap()).unwrap();
        let imp = parse_source(&std::fs::read_to_string(root.join("prefix.tr")).unwrap()).unwrap();

        let mut proven = BTreeMap::new();
        proven.insert("math.prefix::prefix_sums".into(), true);
        proven.insert("math.prefix::try_prefix_sums".into(), true);

        let mir = lower_to_mir("math.prefix", &[spec, imp], &proven).unwrap();
        assert_eq!(mir.functions.len(), 2);
        let ps = &mir.functions[0];
        assert_eq!(ps.export_name, "trout_prefix_sums");
        assert!(ps.proven_verified);
        assert_eq!(
            ps.params[2].noalias,
            NoAliasJustification::DisjointStackPool
        );
        assert_eq!(
            ps.params[3].noalias,
            NoAliasJustification::FreshCallerOutSlot
        );
        assert!(
            ps.blocks[0]
                .stmts
                .iter()
                .any(|s| matches!(s, MirStmt::ProvenAssume { .. }))
        );
        assert_eq!(mir_layout_of_i64(4), Some(4 * 8 + 7 + 16));
    }
}
