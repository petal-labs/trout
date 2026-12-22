//! Stackless `! Async` State-Machine Lowering (`trout-mir::async_lower`).
//!
//! Compiles Trout `! Async` functions with `.await` suspension points into fixed-size,
//! zero-GC `FutureFrame` state machines (`trout_{fn}_init` + `trout_{fn}_poll`) runnable
//! inside fixed-capacity `TaskPool` slots and compilable via both Cranelift and LLVM O3.
//!
//! Fixed `FutureFrame` word layout (`[i64; frame_words]`):
//! - Word 0: `state` (`0` = Start, `1..=N` = waiting on `.await` point `k-1`, `-1` = Completed)
//! - Words `1..=P`: captured function parameters
//! - Words `P+1..=P+L`: locals live across `.await` suspension boundaries
//!
//! Poll output ABI (`out_poll: [i64; 3]`):
//! - Word 0 (`tag`): `0` = `Poll::Pending`, `1` = `Poll::Ready`
//! - Word 1 (`op_id`): await suspension point index (`0..N-1`) when `Pending`, else `0`
//! - Word 2 (`payload`): I/O request argument when `Pending`, final return value when `Ready`

use crate::{
    LowerError, MirBinOp, MirBlock, MirCmp, MirFn, MirModule, MirOperand, MirParam, MirStmt,
    MirTerminator, MirType, NoAliasJustification,
};
use std::collections::BTreeMap;
use trout_check::POOL_SLICE_OVERHEAD;
use trout_syntax::ast::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AsyncFrameSpec {
    pub fn_name: String,
    pub init_export: String,
    pub poll_export: String,
    pub await_points: usize,
    pub frame_words: u64,
    pub frame_bytes: u64,
    pub slot_map: BTreeMap<String, u64>,
}

#[derive(Debug, Clone)]
pub struct LoweredAsyncModule {
    pub mir: MirModule,
    pub frames: Vec<AsyncFrameSpec>,
}

/// Lowers all `! Async` functions in `files` into fixed-size stackless `FutureFrame`
/// state machines (`init` + `poll`) inside a `MirModule`.
pub fn lower_async_to_mir(
    module_name: impl Into<String>,
    files: &[SourceFile],
) -> Result<LoweredAsyncModule, LowerError> {
    let mut functions = Vec::new();
    let mut frames = Vec::new();

    for f in files {
        for item in &f.items {
            if let TopItemKind::Fn(decl) = &item.kind
                && decl.sig.effects.iter().any(|e| e.name == "Async")
            {
                let (spec, init_fn, poll_fn) = lower_single_async_fn(decl)?;
                frames.push(spec);
                functions.push(init_fn);
                functions.push(poll_fn);
            }
        }
    }

    Ok(LoweredAsyncModule {
        mir: MirModule {
            name: module_name.into(),
            functions,
            pool_slice_overhead: POOL_SLICE_OVERHEAD,
        },
        frames,
    })
}

enum AsyncStep<'a> {
    SyncLet {
        name: String,
        expr: &'a Expr,
    },
    AwaitLet {
        bind_name: String,
        arg_expr: Option<&'a Expr>,
    },
    SyncAssign {
        name: String,
        op: AssignOp,
        expr: &'a Expr,
    },
}

fn lower_single_async_fn(decl: &FnDecl) -> Result<(AsyncFrameSpec, MirFn, MirFn), LowerError> {
    let fn_name = decl.sig.name.clone();
    let init_export = format!("trout_{fn_name}_init");
    let poll_export = format!("trout_{fn_name}_poll");

    // 1. Collect parameter slots + local slots in deterministic order.
    let mut slot_map: BTreeMap<String, u64> = BTreeMap::new();
    let mut param_names: Vec<String> = Vec::new();
    let mut next_word = 1u64; // word 0 reserved for `state`

    for p in &decl.sig.params {
        if let Param::Named { name, .. } = p {
            slot_map.insert(name.clone(), next_word);
            param_names.push(name.clone());
            next_word += 1;
        }
    }

    // 2. Flatten body statements into sync steps and `.await` suspension points.
    let mut steps: Vec<AsyncStep<'_>> = Vec::new();
    let mut await_count = 0usize;
    for st in &decl.body.stmts {
        match &st.kind {
            StmtKind::Let { pattern, value, .. } => {
                let name = match pattern {
                    Pattern::Ident(n, _) | Pattern::MutIdent(n, _) => n.clone(),
                    Pattern::Wildcard(_) => format!("_w{next_word}"),
                    _ => {
                        return Err(LowerError {
                            message: "async state machine requires identifier let-binding".into(),
                        });
                    }
                };
                if !slot_map.contains_key(&name) {
                    slot_map.insert(name.clone(), next_word);
                    next_word += 1;
                }
                if let ExprKind::Await(inner) = &value.kind {
                    let arg_expr = match &inner.kind {
                        ExprKind::Call { args, .. } => args.first().map(|a| &a.expr),
                        _ => Some(inner.as_ref()),
                    };
                    steps.push(AsyncStep::AwaitLet {
                        bind_name: name,
                        arg_expr,
                    });
                    await_count += 1;
                } else {
                    steps.push(AsyncStep::SyncLet { name, expr: value });
                }
            }
            StmtKind::Assign { target, op, value } => {
                if let ExprKind::Ident(n) = &target.kind {
                    steps.push(AsyncStep::SyncAssign {
                        name: n.clone(),
                        op: *op,
                        expr: value,
                    });
                }
            }
            _ => {}
        }
    }

    let frame_words = next_word;
    let frame_bytes = frame_words * 8;

    // 3. Emit `trout_{fn}_init(frame: ptr noalias, p0: i64, ...)`
    let mut init_params = vec![MirParam {
        name: "frame".into(),
        ty: MirType::PtrI64,
        readonly: false,
        noalias: NoAliasJustification::MvsExclusiveMut,
    }];
    let mut init_stmts = vec![MirStmt::StoreI64 {
        base: "frame".into(),
        idx: MirOperand::ConstI64(0),
        val: MirOperand::ConstI64(0), // state = Start (0)
        bounds_proven: true,
    }];
    for pname in &param_names {
        init_params.push(MirParam {
            name: pname.clone(),
            ty: MirType::I64,
            readonly: true,
            noalias: NoAliasJustification::None,
        });
        let slot = slot_map[pname];
        init_stmts.push(MirStmt::StoreI64 {
            base: "frame".into(),
            idx: MirOperand::ConstI64(slot as i64),
            val: MirOperand::Local(pname.clone()),
            bounds_proven: true,
        });
    }
    let init_fn = MirFn {
        name: format!("{fn_name}::init"),
        export_name: init_export.clone(),
        params: init_params,
        ret_ty: MirType::Unit,
        locals: BTreeMap::new(),
        blocks: vec![MirBlock {
            label: "entry".into(),
            stmts: init_stmts,
            term: MirTerminator::Return,
        }],
        proven_verified: true,
    };

    // 4. Emit `trout_{fn}_poll(frame: ptr noalias, resume_val: i64, out_poll: ptr noalias)`
    let poll_params = vec![
        MirParam {
            name: "frame".into(),
            ty: MirType::PtrI64,
            readonly: false,
            noalias: NoAliasJustification::MvsExclusiveMut,
        },
        MirParam {
            name: "resume_val".into(),
            ty: MirType::I64,
            readonly: true,
            noalias: NoAliasJustification::None,
        },
        MirParam {
            name: "out_poll".into(),
            ty: MirType::PtrI64,
            readonly: false,
            noalias: NoAliasJustification::FreshCallerOutSlot,
        },
    ];

    let mut poll_locals: BTreeMap<String, MirType> = BTreeMap::new();
    poll_locals.insert("state".into(), MirType::I64);
    let mut tmp_id = 0usize;
    let mut blocks: Vec<MirBlock> = Vec::new();

    // Split steps into segments separated by Await points:
    // Segment 0 runs in state 0, yields at await 0 (next state = 1)
    // Segment k runs in state k (first stores `resume_val` into await_{k-1}.bind_name), yields at await k (next state = k+1)
    // Final segment runs in state `await_count`, stores Ready(tail_expr), sets state = -1.
    struct AsyncSegment<'a> {
        resume_var: Option<String>,
        sync_steps: Vec<&'a AsyncStep<'a>>,
        yield_info: Option<(usize, Option<&'a Expr>)>,
    }

    let mut segments: Vec<AsyncSegment<'_>> = Vec::new();
    let mut cur_resume_var: Option<String> = None;
    let mut cur_sync: Vec<&AsyncStep<'_>> = Vec::new();
    let mut await_idx = 0usize;

    for st in &steps {
        match st {
            AsyncStep::AwaitLet {
                bind_name,
                arg_expr,
            } => {
                segments.push(AsyncSegment {
                    resume_var: cur_resume_var.take(),
                    sync_steps: cur_sync,
                    yield_info: Some((await_idx, *arg_expr)),
                });
                cur_sync = Vec::new();
                cur_resume_var = Some(bind_name.clone());
                await_idx += 1;
            }
            _ => cur_sync.push(st),
        }
    }
    segments.push(AsyncSegment {
        resume_var: cur_resume_var,
        sync_steps: cur_sync,
        yield_info: None,
    });

    // Entry block loads `frame[0]` and dispatches through state switch chain `dispatch_0`, `dispatch_1`, ...
    blocks.push(MirBlock {
        label: "entry".into(),
        stmts: vec![MirStmt::LoadI64 {
            dst: "state".into(),
            base: "frame".into(),
            idx: MirOperand::ConstI64(0),
            bounds_proven: true,
        }],
        term: MirTerminator::Jump("dispatch_0".into()),
    });

    for s_idx in 0..segments.len() {
        let state_bb = format!("state_{s_idx}");
        let next_dispatch = if s_idx + 1 < segments.len() {
            format!("dispatch_{}", s_idx + 1)
        } else {
            "state_done".into()
        };
        blocks.push(MirBlock {
            label: format!("dispatch_{s_idx}"),
            stmts: vec![],
            term: MirTerminator::BranchCmp {
                lhs: MirOperand::Local("state".into()),
                cmp: MirCmp::Eq,
                rhs: MirOperand::ConstI64(s_idx as i64),
                then_bb: state_bb,
                else_bb: next_dispatch,
            },
        });
    }

    // Build each state block
    for (s_idx, seg) in segments.into_iter().enumerate() {
        let AsyncSegment {
            resume_var,
            sync_steps,
            yield_info,
        } = seg;
        let mut stmts = Vec::new();
        if let Some(rv_name) = resume_var {
            let slot = slot_map[&rv_name];
            stmts.push(MirStmt::StoreI64 {
                base: "frame".into(),
                idx: MirOperand::ConstI64(slot as i64),
                val: MirOperand::Local("resume_val".into()),
                bounds_proven: true,
            });
        }
        for step in sync_steps {
            match step {
                AsyncStep::SyncLet { name, expr } => {
                    let val = eval_frame_expr(
                        expr,
                        &slot_map,
                        &mut poll_locals,
                        &mut stmts,
                        &mut tmp_id,
                    )?;
                    let slot = slot_map[name];
                    stmts.push(MirStmt::StoreI64 {
                        base: "frame".into(),
                        idx: MirOperand::ConstI64(slot as i64),
                        val,
                        bounds_proven: true,
                    });
                }
                AsyncStep::SyncAssign { name, op, expr } => {
                    let slot = *slot_map.get(name).ok_or_else(|| LowerError {
                        message: format!("unknown async local `{name}`"),
                    })?;
                    let rhs = eval_frame_expr(
                        expr,
                        &slot_map,
                        &mut poll_locals,
                        &mut stmts,
                        &mut tmp_id,
                    )?;
                    let final_v = if *op == AssignOp::Eq {
                        rhs
                    } else {
                        let cur = fresh_i64("cur", &mut poll_locals, &mut tmp_id);
                        stmts.push(MirStmt::LoadI64 {
                            dst: cur.clone(),
                            base: "frame".into(),
                            idx: MirOperand::ConstI64(slot as i64),
                            bounds_proven: true,
                        });
                        let dst = fresh_i64("upd", &mut poll_locals, &mut tmp_id);
                        let mop = match op {
                            AssignOp::PlusEq => MirBinOp::Add,
                            AssignOp::MinusEq => MirBinOp::Sub,
                            AssignOp::StarEq => MirBinOp::Mul,
                            AssignOp::SlashEq => MirBinOp::Div,
                            AssignOp::Eq => unreachable!(),
                        };
                        stmts.push(MirStmt::BinOp {
                            dst: dst.clone(),
                            op: mop,
                            lhs: MirOperand::Local(cur),
                            rhs,
                            nsw: false,
                        });
                        MirOperand::Local(dst)
                    };
                    stmts.push(MirStmt::StoreI64 {
                        base: "frame".into(),
                        idx: MirOperand::ConstI64(slot as i64),
                        val: final_v,
                        bounds_proven: true,
                    });
                }
                AsyncStep::AwaitLet { .. } => {}
            }
        }

        if let Some((op_id, arg_expr)) = yield_info {
            let payload = if let Some(ae) = arg_expr {
                eval_frame_expr(ae, &slot_map, &mut poll_locals, &mut stmts, &mut tmp_id)?
            } else {
                MirOperand::ConstI64(0)
            };
            // Transition state -> s_idx + 1 and yield Pending(op_id, payload)
            stmts.push(MirStmt::StoreI64 {
                base: "frame".into(),
                idx: MirOperand::ConstI64(0),
                val: MirOperand::ConstI64((s_idx + 1) as i64),
                bounds_proven: true,
            });
            stmts.push(MirStmt::StoreI64 {
                base: "out_poll".into(),
                idx: MirOperand::ConstI64(0),
                val: MirOperand::ConstI64(0), // tag = Pending
                bounds_proven: true,
            });
            stmts.push(MirStmt::StoreI64 {
                base: "out_poll".into(),
                idx: MirOperand::ConstI64(1),
                val: MirOperand::ConstI64(op_id as i64),
                bounds_proven: true,
            });
            stmts.push(MirStmt::StoreI64 {
                base: "out_poll".into(),
                idx: MirOperand::ConstI64(2),
                val: payload,
                bounds_proven: true,
            });
        } else {
            let ret_val = if let Some(tail) = &decl.body.tail {
                eval_frame_expr(tail, &slot_map, &mut poll_locals, &mut stmts, &mut tmp_id)?
            } else {
                MirOperand::ConstI64(0)
            };
            // Mark frame terminal (`state = -1`) and return Ready(ret_val)
            stmts.push(MirStmt::StoreI64 {
                base: "frame".into(),
                idx: MirOperand::ConstI64(0),
                val: MirOperand::ConstI64(-1),
                bounds_proven: true,
            });
            stmts.push(MirStmt::StoreI64 {
                base: "out_poll".into(),
                idx: MirOperand::ConstI64(0),
                val: MirOperand::ConstI64(1), // tag = Ready
                bounds_proven: true,
            });
            stmts.push(MirStmt::StoreI64 {
                base: "out_poll".into(),
                idx: MirOperand::ConstI64(1),
                val: MirOperand::ConstI64(0),
                bounds_proven: true,
            });
            stmts.push(MirStmt::StoreI64 {
                base: "out_poll".into(),
                idx: MirOperand::ConstI64(2),
                val: ret_val,
                bounds_proven: true,
            });
        }

        blocks.push(MirBlock {
            label: format!("state_{s_idx}"),
            stmts,
            term: MirTerminator::Return,
        });
    }

    // Already-completed fallback state (`state_done`)
    blocks.push(MirBlock {
        label: "state_done".into(),
        stmts: vec![
            MirStmt::StoreI64 {
                base: "out_poll".into(),
                idx: MirOperand::ConstI64(0),
                val: MirOperand::ConstI64(1),
                bounds_proven: true,
            },
            MirStmt::StoreI64 {
                base: "out_poll".into(),
                idx: MirOperand::ConstI64(1),
                val: MirOperand::ConstI64(-1),
                bounds_proven: true,
            },
            MirStmt::StoreI64 {
                base: "out_poll".into(),
                idx: MirOperand::ConstI64(2),
                val: MirOperand::ConstI64(0),
                bounds_proven: true,
            },
        ],
        term: MirTerminator::Return,
    });

    let poll_fn = MirFn {
        name: format!("{fn_name}::poll"),
        export_name: poll_export.clone(),
        params: poll_params,
        ret_ty: MirType::Unit,
        locals: poll_locals,
        blocks,
        proven_verified: true,
    };

    let spec = AsyncFrameSpec {
        fn_name,
        init_export,
        poll_export,
        await_points: await_count,
        frame_words,
        frame_bytes,
        slot_map,
    };

    Ok((spec, init_fn, poll_fn))
}

fn fresh_i64(prefix: &str, locals: &mut BTreeMap<String, MirType>, tmp_id: &mut usize) -> String {
    let name = format!("{prefix}_{}", *tmp_id);
    *tmp_id += 1;
    locals.insert(name.clone(), MirType::I64);
    name
}

fn eval_frame_expr(
    expr: &Expr,
    slot_map: &BTreeMap<String, u64>,
    locals: &mut BTreeMap<String, MirType>,
    stmts: &mut Vec<MirStmt>,
    tmp_id: &mut usize,
) -> Result<MirOperand, LowerError> {
    match &expr.kind {
        ExprKind::IntLit(s) => {
            let n = s.replace('_', "").parse::<i64>().map_err(|_| LowerError {
                message: format!("invalid int literal `{s}` in async expr"),
            })?;
            Ok(MirOperand::ConstI64(n))
        }
        ExprKind::Grouped(inner) => eval_frame_expr(inner, slot_map, locals, stmts, tmp_id),
        ExprKind::Ident(name) => {
            let slot = *slot_map.get(name).ok_or_else(|| LowerError {
                message: format!("unknown variable `{name}` in async state machine"),
            })?;
            let dst = fresh_i64("fr", locals, tmp_id);
            stmts.push(MirStmt::LoadI64 {
                dst: dst.clone(),
                base: "frame".into(),
                idx: MirOperand::ConstI64(slot as i64),
                bounds_proven: true,
            });
            Ok(MirOperand::Local(dst))
        }
        ExprKind::Unary {
            op: UnaryOp::Neg,
            expr: inner,
        } => {
            let v = eval_frame_expr(inner, slot_map, locals, stmts, tmp_id)?;
            let dst = fresh_i64("neg", locals, tmp_id);
            stmts.push(MirStmt::BinOp {
                dst: dst.clone(),
                op: MirBinOp::Sub,
                lhs: MirOperand::ConstI64(0),
                rhs: v,
                nsw: false,
            });
            Ok(MirOperand::Local(dst))
        }
        ExprKind::Binary { op, lhs, rhs } => {
            let l = eval_frame_expr(lhs, slot_map, locals, stmts, tmp_id)?;
            let r = eval_frame_expr(rhs, slot_map, locals, stmts, tmp_id)?;
            let mop = match op {
                BinOp::Add => MirBinOp::Add,
                BinOp::Sub => MirBinOp::Sub,
                BinOp::Mul => MirBinOp::Mul,
                BinOp::Div => MirBinOp::Div,
                BinOp::Rem => MirBinOp::Rem,
                _ => {
                    return Err(LowerError {
                        message: format!("unsupported binary op `{op:?}` in async state machine"),
                    });
                }
            };
            let dst = fresh_i64("ab", locals, tmp_id);
            stmts.push(MirStmt::BinOp {
                dst: dst.clone(),
                op: mop,
                lhs: l,
                rhs: r,
                nsw: false,
            });
            Ok(MirOperand::Local(dst))
        }
        _ => Err(LowerError {
            message: format!("unsupported expr in async state machine: {:?}", expr.kind),
        }),
    }
}
