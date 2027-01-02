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
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use trout_check::POOL_SLICE_OVERHEAD;
use trout_syntax::ast::*;

/// Event tags passed into compiled scoped `async scope` `poll` state machines.
pub const EV_START: i64 = 0;
pub const EV_CHILD_OK: i64 = 1;
pub const EV_CHILD_ERR: i64 = 2;
pub const EV_CANCEL_ACK: i64 = 3;

/// Output command tags written to `out_poll[0]` by compiled scoped `async scope` `poll` machines.
pub const POLL_PENDING: i64 = 0;
pub const POLL_READY_OK: i64 = 1;
pub const POLL_READY_ERR: i64 = 2;
pub const POLL_SPAWN_PAIR: i64 = 3;
pub const POLL_CANCEL_CHILD: i64 = 4;

/// Deterministic error codes emitted by compiled `async scope` / `p.try_split` state machines.
pub const ERR_POOL_FULL: i64 = -101;
pub const ERR_ALREADY_DONE: i64 = -102;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AsyncFrameSpec {
    pub fn_name: String,
    pub init_export: String,
    pub poll_export: String,
    pub await_points: usize,
    pub is_scoped: bool,
    pub child_count: usize,
    pub poll_out_words: usize,
    pub frame_words: u64,
    pub frame_bytes: u64,
    pub slot_map: BTreeMap<String, u64>,
}

#[derive(Debug, Clone)]
pub struct LoweredAsyncModule {
    pub mir: MirModule,
    pub frames: Vec<AsyncFrameSpec>,
}

/// Lowers all `! Async` (and `[!E: Async]`) functions in `files` into fixed-size stackless
/// `FutureFrame` state machines (`init` + `poll`) inside a `MirModule`. Effect-polymorphic
/// `[!E]` combinators instantiated with async callbacks are specialized inline before lowering.
pub fn lower_async_to_mir(
    module_name: impl Into<String>,
    files: &[SourceFile],
) -> Result<LoweredAsyncModule, LowerError> {
    ASYNC_EXTERNS.with(|c| {
        *c.borrow_mut() = AsyncExterns {
            sigs: collect_scalar_externs(files),
            blocking: collect_blocking_externs(files),
            units: collect_unit_externs(files),
            used: BTreeSet::new(),
        };
    });
    let lowered = lower_async_files(module_name.into(), files);
    let used = ASYNC_EXTERNS.with(|c| std::mem::take(&mut c.borrow_mut().used));
    let mut lowered = lowered?;
    {
        // Calls into C reuse the synchronous guard wrappers: `req` traps 101 before the
        // foreign call and `ens` traps 102 after it, inside `poll`.
        let (externs, wrappers) = crate::lower::lower_ffi_wrappers(files, &used)?;
        lowered.mir.extern_fns.extend(externs);
        lowered.mir.functions.extend(wrappers);
        lowered
            .mir
            .functions
            .sort_by(|a, b| a.export_name.cmp(&b.export_name));
    }
    Ok(lowered)
}

#[derive(Default)]
struct AsyncExterns {
    /// `trusted extern` functions callable from a frame: name -> arity.
    sigs: BTreeMap<String, usize>,
    /// `@blocking` externs and their worker ids (their rank by name, as in the C header).
    blocking: BTreeMap<String, usize>,
    /// Callable externs that return `()`.
    units: BTreeSet<String>,
    used: BTreeSet<String>,
}

thread_local! {
    static ASYNC_EXTERNS: RefCell<AsyncExterns> = RefCell::new(AsyncExterns::default());
}

/// Externs whose parameters and result are integer-class C scalars. Frame slots are 64-bit
/// words, so floating-point and unit signatures are not callable from an async frame.
fn collect_scalar_externs(files: &[SourceFile]) -> BTreeMap<String, usize> {
    fn is_int(t: &TypeExpr) -> bool {
        matches!(&t.kind, TypeKind::Named { path, .. }
            if matches!(path.last_ident(),
                "i8" | "i16" | "i32" | "i64" | "u8" | "u16" | "u32" | "u64" | "bool"))
    }
    let mut out = BTreeMap::new();
    for f in files {
        for item in &f.items {
            let TopItemKind::ExternBlock(b) = &item.kind else {
                continue;
            };
            for sig in &b.fns {
                let params_ok = sig
                    .params
                    .iter()
                    .all(|p| matches!(p, Param::Named { ty: ParamType::Type(t), .. } if is_int(t)));
                if params_ok && sig.ret_type.as_ref().is_none_or(is_int) {
                    out.insert(sig.name.clone(), sig.params.len());
                }
            }
        }
    }
    out
}

fn collect_unit_externs(files: &[SourceFile]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for f in files {
        for item in &f.items {
            if let TopItemKind::ExternBlock(b) = &item.kind {
                out.extend(
                    b.fns
                        .iter()
                        .filter(|s| s.ret_type.is_none())
                        .map(|s| s.name.clone()),
                );
            }
        }
    }
    out
}

/// Worker ids of the `@blocking` externs: the same name-sorted ranks the C header publishes.
fn collect_blocking_externs(files: &[SourceFile]) -> BTreeMap<String, usize> {
    let mut names = BTreeSet::new();
    for f in files {
        for item in &f.items {
            if let TopItemKind::ExternBlock(b) = &item.kind {
                for (i, sig) in b.fns.iter().enumerate() {
                    if b.is_blocking(i) {
                        names.insert(sig.name.clone());
                    }
                }
            }
        }
    }
    names
        .into_iter()
        .enumerate()
        .map(|(id, n)| (n, id))
        .collect()
}

fn lower_async_files(
    module_name: String,
    files: &[SourceFile],
) -> Result<LoweredAsyncModule, LowerError> {
    let mut fn_map: BTreeMap<String, &FnDecl> = BTreeMap::new();
    for f in files {
        for item in &f.items {
            if let TopItemKind::Fn(decl) = &item.kind {
                fn_map.insert(decl.sig.name.clone(), decl);
            }
        }
    }

    let mut functions = Vec::new();
    let mut frames = Vec::new();

    for f in files {
        for item in &f.items {
            if let TopItemKind::Fn(decl) = &item.kind
                && is_direct_async_decl(decl)
            {
                let mut counter = 0usize;
                let specialized = specialize_poly_async_fn(decl, &fn_map, &mut counter);
                let (spec, mut init_fn, mut poll_fn) = lower_single_async_fn(&specialized)?;
                let exported = f.std_module.is_none() && item.visibility.is_public();
                init_fn.exported = exported;
                poll_fn.exported = exported;
                frames.push(spec);
                functions.push(init_fn);
                functions.push(poll_fn);
            }
        }
    }

    Ok(LoweredAsyncModule {
        mir: MirModule {
            origins: Default::default(),
            name: module_name,
            functions,
            extern_fns: Vec::new(),
            pool_slice_overhead: POOL_SLICE_OVERHEAD,
        },
        frames,
    })
}

fn is_direct_async_decl(decl: &FnDecl) -> bool {
    decl.sig.effects.iter().any(|e| {
        e.name == "Async"
            || decl.sig.generics.iter().any(|g| {
                g.is_effect
                    && g.name == e.name
                    && g.bounds.iter().any(|b| b.last_ident() == "Async")
            })
    })
}

fn specialize_poly_async_fn(
    decl: &FnDecl,
    fn_map: &BTreeMap<String, &FnDecl>,
    counter: &mut usize,
) -> FnDecl {
    let mut out = decl.clone();
    out.body = specialize_block(&decl.body, fn_map, counter, 0);
    out
}

fn specialize_block(
    blk: &Block,
    fn_map: &BTreeMap<String, &FnDecl>,
    counter: &mut usize,
    depth: usize,
) -> Block {
    if depth > 4 {
        return blk.clone();
    }
    let mut new_stmts = Vec::new();
    for st in &blk.stmts {
        if let StmtKind::Let {
            is_mut,
            pattern,
            ty,
            value,
        } = &st.kind
            && let Some((mut expanded_stmts, tail_expr)) =
                try_expand_poly_call(value, fn_map, counter, depth + 1)
        {
            new_stmts.append(&mut expanded_stmts);
            if let Some(tail) = tail_expr {
                new_stmts.push(Stmt {
                    comments: st.comments.clone(),
                    kind: StmtKind::Let {
                        is_mut: *is_mut,
                        pattern: pattern.clone(),
                        ty: ty.clone(),
                        value: tail,
                    },
                    span: st.span,
                });
            }
            continue;
        }
        new_stmts.push(st.clone());
    }
    let new_tail = if let Some(tail) = &blk.tail {
        if let Some((mut expanded_stmts, expanded_tail)) =
            try_expand_poly_call(tail, fn_map, counter, depth + 1)
        {
            new_stmts.append(&mut expanded_stmts);
            expanded_tail.map(Box::new)
        } else {
            Some(tail.clone())
        }
    } else {
        None
    };
    Block {
        stmts: new_stmts,
        tail: new_tail,
        span: blk.span,
    }
}

fn try_expand_poly_call(
    expr: &Expr,
    fn_map: &BTreeMap<String, &FnDecl>,
    counter: &mut usize,
    depth: usize,
) -> Option<(Vec<Stmt>, Option<Expr>)> {
    let unwrapped = match &expr.kind {
        ExprKind::Await(inner) | ExprKind::Grouped(inner) => inner.as_ref(),
        _ => expr,
    };
    let ExprKind::Call { callee, args } = &unwrapped.kind else {
        return None;
    };
    let cname = match &callee.kind {
        ExprKind::Ident(n) => n.as_str(),
        ExprKind::Path(p) => p.last_ident(),
        ExprKind::Bracket { target, .. } => match &target.kind {
            ExprKind::Ident(n) => n.as_str(),
            ExprKind::Path(p) => p.last_ident(),
            _ => return None,
        },
        _ => return None,
    };
    let callee_decl = *fn_map.get(cname)?;
    let has_fn_param = callee_decl.sig.params.iter().any(|p| {
        matches!(
            p,
            Param::Named {
                ty: ParamType::Type(TypeExpr {
                    kind: TypeKind::Fn { .. },
                    ..
                }),
                ..
            }
        )
    });
    if !has_fn_param && !callee_decl.sig.generics.iter().any(|g| g.is_effect) {
        return None;
    }

    let id = *counter;
    *counter += 1;
    let prefix = format!("_p{id}_");

    let mut value_subst: BTreeMap<String, Expr> = BTreeMap::new();
    let mut cb_subst: BTreeMap<String, (Vec<String>, Expr)> = BTreeMap::new();
    let mut stmts_out: Vec<Stmt> = Vec::new();

    for (param, arg) in callee_decl.sig.params.iter().zip(args.iter()) {
        let Param::Named { name, ty, span, .. } = param else {
            continue;
        };
        if matches!(
            ty,
            ParamType::Type(TypeExpr {
                kind: TypeKind::Fn { .. },
                ..
            })
        ) {
            match &arg.expr.kind {
                ExprKind::Closure { params, body, .. } => {
                    cb_subst.insert(name.clone(), (params.clone(), body.as_ref().clone()));
                }
                ExprKind::Ident(fn_ref) if fn_map.contains_key(fn_ref) => {
                    let pname = format!("{prefix}cb_arg");
                    let call_body = Expr {
                        kind: ExprKind::Await(Box::new(Expr {
                            kind: ExprKind::Call {
                                callee: Box::new(Expr {
                                    kind: ExprKind::Ident(fn_ref.clone()),
                                    span: arg.span,
                                }),
                                args: vec![CallArg {
                                    mode: ParamMode::In,
                                    expr: Expr {
                                        kind: ExprKind::Ident(pname.clone()),
                                        span: arg.span,
                                    },
                                    span: arg.span,
                                }],
                            },
                            span: arg.span,
                        })),
                        span: arg.span,
                    };
                    cb_subst.insert(name.clone(), (vec![pname], call_body));
                }
                _ => return None,
            }
        } else {
            let fresh = format!("{prefix}{name}");
            stmts_out.push(Stmt {
                comments: vec![],
                kind: StmtKind::Let {
                    is_mut: false,
                    pattern: Pattern::Ident(fresh.clone(), *span),
                    ty: None,
                    value: arg.expr.clone(),
                },
                span: *span,
            });
            value_subst.insert(
                name.clone(),
                Expr {
                    kind: ExprKind::Ident(fresh),
                    span: *span,
                },
            );
        }
    }

    for st in &callee_decl.body.stmts {
        match &st.kind {
            StmtKind::Let {
                is_mut,
                pattern,
                ty,
                value,
            } => {
                let substituted = subst_expr_for_poly(value, &value_subst, &cb_subst);
                let new_pat = match pattern {
                    Pattern::Ident(n, sp) => {
                        let fresh = format!("{prefix}{n}");
                        value_subst.insert(
                            n.clone(),
                            Expr {
                                kind: ExprKind::Ident(fresh.clone()),
                                span: *sp,
                            },
                        );
                        Pattern::Ident(fresh, *sp)
                    }
                    Pattern::MutIdent(n, sp) => {
                        let fresh = format!("{prefix}{n}");
                        value_subst.insert(
                            n.clone(),
                            Expr {
                                kind: ExprKind::Ident(fresh.clone()),
                                span: *sp,
                            },
                        );
                        Pattern::MutIdent(fresh, *sp)
                    }
                    other => other.clone(),
                };
                stmts_out.push(Stmt {
                    comments: st.comments.clone(),
                    kind: StmtKind::Let {
                        is_mut: *is_mut,
                        pattern: new_pat,
                        ty: ty.clone(),
                        value: substituted,
                    },
                    span: st.span,
                });
            }
            StmtKind::Assign { target, op, value } => {
                let new_target = subst_expr_for_poly(target, &value_subst, &cb_subst);
                let new_value = subst_expr_for_poly(value, &value_subst, &cb_subst);
                stmts_out.push(Stmt {
                    comments: st.comments.clone(),
                    kind: StmtKind::Assign {
                        target: new_target,
                        op: *op,
                        value: new_value,
                    },
                    span: st.span,
                });
            }
            StmtKind::Expr(e) => {
                stmts_out.push(Stmt {
                    comments: st.comments.clone(),
                    kind: StmtKind::Expr(subst_expr_for_poly(e, &value_subst, &cb_subst)),
                    span: st.span,
                });
            }
            StmtKind::Pool { name, value } => {
                let fresh = format!("{prefix}{name}");
                let val = subst_expr_for_poly(value, &value_subst, &cb_subst);
                value_subst.insert(
                    name.clone(),
                    Expr {
                        kind: ExprKind::Ident(fresh.clone()),
                        span: st.span,
                    },
                );
                stmts_out.push(Stmt {
                    comments: st.comments.clone(),
                    kind: StmtKind::Pool {
                        name: fresh,
                        value: val,
                    },
                    span: st.span,
                });
            }
        }
    }

    let tail = callee_decl
        .body
        .tail
        .as_ref()
        .map(|t| subst_expr_for_poly(t, &value_subst, &cb_subst));

    let specialized_blk = specialize_block(
        &Block {
            stmts: stmts_out,
            tail: tail.map(Box::new),
            span: expr.span,
        },
        fn_map,
        counter,
        depth,
    );
    Some((specialized_blk.stmts, specialized_blk.tail.map(|b| *b)))
}

fn subst_expr_for_poly(
    expr: &Expr,
    value_subst: &BTreeMap<String, Expr>,
    cb_subst: &BTreeMap<String, (Vec<String>, Expr)>,
) -> Expr {
    let kind = match &expr.kind {
        ExprKind::Ident(n) => {
            if let Some(rep) = value_subst.get(n) {
                return rep.clone();
            }
            ExprKind::Ident(n.clone())
        }
        ExprKind::Grouped(inner) => {
            ExprKind::Grouped(Box::new(subst_expr_for_poly(inner, value_subst, cb_subst)))
        }
        ExprKind::Await(inner) => {
            ExprKind::Await(Box::new(subst_expr_for_poly(inner, value_subst, cb_subst)))
        }
        ExprKind::Try(inner) => {
            ExprKind::Try(Box::new(subst_expr_for_poly(inner, value_subst, cb_subst)))
        }
        ExprKind::Unary { op, expr: inner } => ExprKind::Unary {
            op: *op,
            expr: Box::new(subst_expr_for_poly(inner, value_subst, cb_subst)),
        },
        ExprKind::Binary { op, lhs, rhs } => ExprKind::Binary {
            op: *op,
            lhs: Box::new(subst_expr_for_poly(lhs, value_subst, cb_subst)),
            rhs: Box::new(subst_expr_for_poly(rhs, value_subst, cb_subst)),
        },
        ExprKind::Field { target, name } => ExprKind::Field {
            target: Box::new(subst_expr_for_poly(target, value_subst, cb_subst)),
            name: name.clone(),
        },
        ExprKind::Call { callee, args } => {
            let new_args: Vec<CallArg> = args
                .iter()
                .map(|a| CallArg {
                    mode: a.mode,
                    expr: subst_expr_for_poly(&a.expr, value_subst, cb_subst),
                    span: a.span,
                })
                .collect();
            if let ExprKind::Ident(cb_name) = &callee.kind
                && let Some((cb_params, cb_body)) = cb_subst.get(cb_name)
            {
                let mut inner_subst = value_subst.clone();
                for (p, a) in cb_params.iter().zip(new_args.iter()) {
                    inner_subst.insert(p.clone(), a.expr.clone());
                }
                return subst_expr_for_poly(cb_body, &inner_subst, cb_subst);
            }
            ExprKind::Call {
                callee: Box::new(subst_expr_for_poly(callee, value_subst, cb_subst)),
                args: new_args,
            }
        }
        other => other.clone(),
    };
    Expr {
        kind,
        span: expr.span,
    }
}

enum AsyncStep<'a> {
    SyncLet {
        name: String,
        expr: &'a Expr,
    },
    AwaitLet {
        bind_name: String,
        arg_expr: Option<&'a Expr>,
        /// The suspension's op code when it is not the next await ordinal: a `@blocking`
        /// call yields `BLOCKING_OP_BASE + worker id` so the host offloads it.
        op_override: Option<usize>,
    },
    SyncAssign {
        name: String,
        op: AssignOp,
        expr: &'a Expr,
    },
    /// An expression statement, run for its effect (a guarded C call returning unit).
    SyncCall {
        expr: &'a Expr,
    },
}

/// First op code of a `@blocking` suspension; it equals the runtime's FFI blocking mode base.
const BLOCKING_OP_BASE: usize = 1024;

/// `(worker id, argument)` when `expr` is a call to a `@blocking` extern.
fn blocking_call(expr: &Expr) -> Result<Option<(usize, &Expr)>, LowerError> {
    let ExprKind::Call { callee, args } = &expr.kind else {
        return Ok(None);
    };
    let ExprKind::Ident(name) = &callee.kind else {
        return Ok(None);
    };
    let Some(id) = ASYNC_EXTERNS.with(|c| c.borrow().blocking.get(name).copied()) else {
        return Ok(None);
    };
    match args.as_slice() {
        [arg] => Ok(Some((id, &arg.expr))),
        _ => Err(LowerError::new(format!(
            "`@blocking` call to `{name}` takes exactly one argument"
        ))),
    }
}

fn lower_single_async_fn(decl: &FnDecl) -> Result<(AsyncFrameSpec, MirFn, MirFn), LowerError> {
    if has_async_scope(&decl.body) {
        return lower_scoped_async_fn(decl);
    }
    lower_sequential_async_fn(decl)
}

fn unwrap_try(expr: &Expr) -> &Expr {
    match &expr.kind {
        ExprKind::Try(inner) | ExprKind::Grouped(inner) => unwrap_try(inner),
        _ => expr,
    }
}

fn has_async_scope(body: &Block) -> bool {
    body.stmts.iter().any(|st| match &st.kind {
        StmtKind::Let { value, .. } => {
            matches!(unwrap_try(value).kind, ExprKind::AsyncScope { .. })
        }
        StmtKind::Expr(e) => matches!(unwrap_try(e).kind, ExprKind::AsyncScope { .. }),
        _ => false,
    }) || body
        .tail
        .as_ref()
        .is_some_and(|e| matches!(unwrap_try(e).kind, ExprKind::AsyncScope { .. }))
}

fn is_try_split_call(expr: &Expr) -> Option<(&Expr, &Expr, &Expr)> {
    if let ExprKind::Call { callee, args } = &unwrap_try(expr).kind
        && let ExprKind::Field { target, name } = &callee.kind
        && name == "try_split"
        && args.len() == 2
    {
        return Some((target.as_ref(), &args[0].expr, &args[1].expr));
    }
    None
}

fn extract_spawn_arg(expr: &Expr) -> Option<&Expr> {
    if let ExprKind::Call { callee, args } = &unwrap_try(expr).kind
        && let ExprKind::Field { name, .. } = &callee.kind
        && name == "spawn"
        && let Some(first_arg) = args.first()
    {
        // `s.spawn(fetch_x(arg0, ...))` -> extract inner call's first argument if call, else arg expr
        return match &first_arg.expr.kind {
            ExprKind::Call {
                args: inner_args, ..
            } => inner_args.first().map(|a| &a.expr),
            _ => Some(&first_arg.expr),
        };
    }
    None
}

/// Lowers a structured `! Async` function containing `p.try_split(a, b)?` and
/// `async scope(mut tasks) |s| { s.spawn(...); s.spawn(...); s.try_join(f0, f1).await }`
/// into a fixed-size stackless `AsyncScopeFrame` (`init` + `poll`) enforcing:
/// - Disjoint subpool capacity checks (`sz_a >= 0 && sz_b >= 0 && sz_a + sz_b <= p_rem`)
/// - Eager sibling cancellation (`POLL_CANCEL_CHILD`) on first `EV_CHILD_ERR`
/// - Completion-before-reclaim (`POLL_READY_ERR` emitted ONLY after both `child*_io == 0`)
/// - Deterministic root-cause error preservation (`saved_err` never overwritten by `Cancelled`)
fn lower_scoped_async_fn(decl: &FnDecl) -> Result<(AsyncFrameSpec, MirFn, MirFn), LowerError> {
    let fn_name = decl.sig.name.clone();
    let init_export = format!("trout_{fn_name}_init");
    let poll_export = format!("trout_{fn_name}_poll");

    // Reserved fixed header words in AsyncScopeFrame:
    // 0: state (0=Start, 1=Joining, 2=DrainingCancel, -1=Done)
    // 1: child0_done (0=pending, 1=Ok, 2=Err, 3=CancelAck)
    // 2: child1_done
    // 3: child0_io   (1=in-flight, 0=acked)
    // 4: child1_io   (1=in-flight, 0=acked)
    // 5: err_seen    (0=no, 1=yes)
    // 6: saved_err   (first root error code)
    // 7: subpool_a_rem
    // 8: subpool_b_rem
    const HDR_WORDS: u64 = 9;
    let mut slot_map: BTreeMap<String, u64> = BTreeMap::new();
    let mut param_names: Vec<String> = Vec::new();
    let mut next_word = HDR_WORDS;

    for p in &decl.sig.params {
        if let Param::Named { name, .. } = p {
            slot_map.insert(name.clone(), next_word);
            param_names.push(name.clone());
            next_word += 1;
        }
    }

    // Partition function body around the `async scope` expression.
    let mut pre_lets: Vec<(String, &Expr)> = Vec::new();
    let mut split_info: Option<(&Expr, &Expr, &Expr)> = None;
    let mut scope_block: Option<&Block> = None;
    let mut scope_bind_a = String::from("_scope_a");
    let mut scope_bind_b = String::from("_scope_b");
    let mut post_lets: Vec<(String, &Expr)> = Vec::new();

    for st in &decl.body.stmts {
        if scope_block.is_none() {
            match &st.kind {
                StmtKind::Let { pattern, value, .. } => {
                    if let ExprKind::AsyncScope { body, .. } = &unwrap_try(value).kind {
                        scope_block = Some(body);
                        if let Pattern::Tuple(pats, _) = pattern
                            && pats.len() == 2
                        {
                            if let Pattern::Ident(n, _) | Pattern::MutIdent(n, _) = &pats[0] {
                                scope_bind_a = n.clone();
                            }
                            if let Pattern::Ident(n, _) | Pattern::MutIdent(n, _) = &pats[1] {
                                scope_bind_b = n.clone();
                            }
                        }
                    } else if let Some((pool_target, sz_a, sz_b)) = is_try_split_call(value) {
                        split_info = Some((pool_target, sz_a, sz_b));
                        if let Pattern::Tuple(pats, _) = pattern
                            && pats.len() == 2
                        {
                            if let Pattern::Ident(n, _) | Pattern::MutIdent(n, _) = &pats[0] {
                                slot_map.insert(n.clone(), 7);
                            }
                            if let Pattern::Ident(n, _) | Pattern::MutIdent(n, _) = &pats[1] {
                                slot_map.insert(n.clone(), 8);
                            }
                        }
                    } else if let Pattern::Ident(n, _) | Pattern::MutIdent(n, _) = pattern {
                        if !slot_map.contains_key(n) {
                            slot_map.insert(n.clone(), next_word);
                            next_word += 1;
                        }
                        pre_lets.push((n.clone(), value));
                    }
                }
                StmtKind::Expr(e) => {
                    if let ExprKind::AsyncScope { body, .. } = &unwrap_try(e).kind {
                        scope_block = Some(body);
                    }
                }
                _ => {}
            }
        } else if let StmtKind::Let { pattern, value, .. } = &st.kind
            && let Pattern::Ident(n, _) | Pattern::MutIdent(n, _) = pattern
        {
            if !slot_map.contains_key(n) {
                slot_map.insert(n.clone(), next_word);
                next_word += 1;
            }
            post_lets.push((n.clone(), value));
        }
    }

    if scope_block.is_none()
        && let Some(tail) = &decl.body.tail
        && let ExprKind::AsyncScope { body, .. } = &unwrap_try(tail).kind
    {
        scope_block = Some(body);
    }

    let scope_body = scope_block
        .ok_or_else(|| LowerError::new("expected `async scope` block in scoped async function"))?;

    // Extract the 2 sibling `s.spawn(...)` expressions (plus any pre-spawn lets inside the scope).
    let mut spawn_args: Vec<Option<&Expr>> = Vec::new();
    for st in &scope_body.stmts {
        if let StmtKind::Let { pattern, value, .. } = &st.kind {
            if let Some(arg) = extract_spawn_arg(value) {
                spawn_args.push(Some(arg));
            } else if let Pattern::Ident(n, _) | Pattern::MutIdent(n, _) = pattern {
                if !slot_map.contains_key(n) {
                    slot_map.insert(n.clone(), next_word);
                    next_word += 1;
                }
                pre_lets.push((n.clone(), value));
            }
        }
    }
    if spawn_args.len() != 2 {
        return Err(LowerError::new(format!(
            "`async scope` lowering requires 2 `s.spawn(...)` siblings, found {}",
            spawn_args.len()
        )));
    }

    let slot_a = *slot_map.entry(scope_bind_a.clone()).or_insert_with(|| {
        let w = next_word;
        next_word += 1;
        w
    });
    let slot_b = *slot_map.entry(scope_bind_b.clone()).or_insert_with(|| {
        let w = next_word;
        next_word += 1;
        w
    });

    let frame_words = next_word;
    let frame_bytes = frame_words * 8;

    // 1. Emit `trout_{fn}_init(frame: ptr noalias, p0: i64, ...)`
    let mut init_params = vec![MirParam {
        name: "frame".into(),
        ty: MirType::PtrI64,
        readonly: false,
        noalias: NoAliasJustification::MvsExclusiveMut,
    }];
    let mut init_stmts = Vec::new();
    for w in 0..HDR_WORDS {
        init_stmts.push(MirStmt::StoreI64 {
            base: "frame".into(),
            idx: MirOperand::ConstI64(w as i64),
            val: MirOperand::ConstI64(0),
            bounds_proven: true,
        });
    }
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
        exported: false,
    };

    // 2. Emit `trout_{fn}_poll(frame: ptr noalias, ev_kind: i64, ev_child: i64, ev_val: i64, out_poll: ptr noalias)`
    let poll_params = vec![
        MirParam {
            name: "frame".into(),
            ty: MirType::PtrI64,
            readonly: false,
            noalias: NoAliasJustification::MvsExclusiveMut,
        },
        MirParam {
            name: "ev_kind".into(),
            ty: MirType::I64,
            readonly: true,
            noalias: NoAliasJustification::None,
        },
        MirParam {
            name: "ev_child".into(),
            ty: MirType::I64,
            readonly: true,
            noalias: NoAliasJustification::None,
        },
        MirParam {
            name: "ev_val".into(),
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
    poll_locals.insert("io0".into(), MirType::I64);
    poll_locals.insert("io1".into(), MirType::I64);
    poll_locals.insert("io_tot".into(), MirType::I64);
    poll_locals.insert("err_seen".into(), MirType::I64);
    poll_locals.insert("saved_err".into(), MirType::I64);
    let mut tmp_id = 0usize;
    let mut blocks: Vec<MirBlock> = Vec::new();

    let emit_out = |stmts: &mut Vec<MirStmt>,
                    w0: MirOperand,
                    w1: MirOperand,
                    w2: MirOperand,
                    w3: MirOperand,
                    w4: MirOperand| {
        for (i, v) in [w0, w1, w2, w3, w4].into_iter().enumerate() {
            stmts.push(MirStmt::StoreI64 {
                base: "out_poll".into(),
                idx: MirOperand::ConstI64(i as i64),
                val: v,
                bounds_proven: true,
            });
        }
    };

    // entry -> dispatch_start -> dispatch_active
    blocks.push(MirBlock {
        label: "entry".into(),
        stmts: vec![MirStmt::LoadI64 {
            dst: "state".into(),
            base: "frame".into(),
            idx: MirOperand::ConstI64(0),
            bounds_proven: true,
        }],
        term: MirTerminator::BranchCmp {
            lhs: MirOperand::Local("state".into()),
            cmp: MirCmp::Eq,
            rhs: MirOperand::ConstI64(0),
            then_bb: "st_start".into(),
            else_bb: "dispatch_active".into(),
        },
    });
    blocks.push(MirBlock {
        label: "dispatch_active".into(),
        stmts: vec![],
        term: MirTerminator::BranchCmp {
            lhs: MirOperand::Local("state".into()),
            cmp: MirCmp::Gt,
            rhs: MirOperand::ConstI64(0),
            then_bb: "st_active".into(),
            else_bb: "st_done".into(),
        },
    });

    // st_start: evaluate pre_lets + optional p.try_split check
    let mut start_stmts = Vec::new();
    for (name, expr) in &pre_lets {
        let val = eval_frame_expr(
            expr,
            &slot_map,
            &mut poll_locals,
            &mut start_stmts,
            &mut tmp_id,
        )?;
        let slot = slot_map[name];
        start_stmts.push(MirStmt::StoreI64 {
            base: "frame".into(),
            idx: MirOperand::ConstI64(slot as i64),
            val,
            bounds_proven: true,
        });
    }
    if let Some((pool_target, sz_a_expr, sz_b_expr)) = split_info {
        let pool_rem_op = eval_frame_expr(
            pool_target,
            &slot_map,
            &mut poll_locals,
            &mut start_stmts,
            &mut tmp_id,
        )?;
        let sz_a_op = eval_frame_expr(
            sz_a_expr,
            &slot_map,
            &mut poll_locals,
            &mut start_stmts,
            &mut tmp_id,
        )?;
        let sz_b_op = eval_frame_expr(
            sz_b_expr,
            &slot_map,
            &mut poll_locals,
            &mut start_stmts,
            &mut tmp_id,
        )?;
        start_stmts.push(MirStmt::StoreI64 {
            base: "frame".into(),
            idx: MirOperand::ConstI64(7),
            val: sz_a_op.clone(),
            bounds_proven: true,
        });
        start_stmts.push(MirStmt::StoreI64 {
            base: "frame".into(),
            idx: MirOperand::ConstI64(8),
            val: sz_b_op.clone(),
            bounds_proven: true,
        });
        let need_var = fresh_i64("split_need", &mut poll_locals, &mut tmp_id);
        start_stmts.push(MirStmt::BinOp {
            dst: need_var.clone(),
            op: MirBinOp::Add,
            lhs: sz_a_op.clone(),
            rhs: sz_b_op.clone(),
            nsw: false,
        });
        blocks.push(MirBlock {
            label: "st_start".into(),
            stmts: start_stmts,
            term: MirTerminator::BranchCmp {
                lhs: sz_a_op,
                cmp: MirCmp::Lt,
                rhs: MirOperand::ConstI64(0),
                then_bb: "st_pool_full".into(),
                else_bb: "check_split_b".into(),
            },
        });
        blocks.push(MirBlock {
            label: "check_split_b".into(),
            stmts: vec![],
            term: MirTerminator::BranchCmp {
                lhs: sz_b_op,
                cmp: MirCmp::Lt,
                rhs: MirOperand::ConstI64(0),
                then_bb: "st_pool_full".into(),
                else_bb: "check_split_sum".into(),
            },
        });
        blocks.push(MirBlock {
            label: "check_split_sum".into(),
            stmts: vec![],
            term: MirTerminator::BranchCmp {
                lhs: MirOperand::Local(need_var),
                cmp: MirCmp::Gt,
                rhs: pool_rem_op,
                then_bb: "st_pool_full".into(),
                else_bb: "st_spawn".into(),
            },
        });
    } else {
        blocks.push(MirBlock {
            label: "st_start".into(),
            stmts: start_stmts,
            term: MirTerminator::Jump("st_spawn".into()),
        });
    }

    // st_pool_full
    let mut pf_stmts = vec![MirStmt::StoreI64 {
        base: "frame".into(),
        idx: MirOperand::ConstI64(0),
        val: MirOperand::ConstI64(-1),
        bounds_proven: true,
    }];
    emit_out(
        &mut pf_stmts,
        MirOperand::ConstI64(POLL_READY_ERR),
        MirOperand::ConstI64(ERR_POOL_FULL),
        MirOperand::ConstI64(0),
        MirOperand::ConstI64(0),
        MirOperand::ConstI64(0),
    );
    blocks.push(MirBlock {
        label: "st_pool_full".into(),
        stmts: pf_stmts,
        term: MirTerminator::Return,
    });

    // st_spawn: evaluate child0 & child1 spawn arguments, mark both I/Os active, emit POLL_SPAWN_PAIR
    let mut sp_stmts = Vec::new();
    let arg0 = if let Some(ae) = spawn_args[0] {
        eval_frame_expr(ae, &slot_map, &mut poll_locals, &mut sp_stmts, &mut tmp_id)?
    } else {
        MirOperand::ConstI64(0)
    };
    let arg1 = if let Some(ae) = spawn_args[1] {
        eval_frame_expr(ae, &slot_map, &mut poll_locals, &mut sp_stmts, &mut tmp_id)?
    } else {
        MirOperand::ConstI64(0)
    };
    let bud0 = fresh_i64("bud0", &mut poll_locals, &mut tmp_id);
    let bud1 = fresh_i64("bud1", &mut poll_locals, &mut tmp_id);
    sp_stmts.push(MirStmt::LoadI64 {
        dst: bud0.clone(),
        base: "frame".into(),
        idx: MirOperand::ConstI64(7),
        bounds_proven: true,
    });
    sp_stmts.push(MirStmt::LoadI64 {
        dst: bud1.clone(),
        base: "frame".into(),
        idx: MirOperand::ConstI64(8),
        bounds_proven: true,
    });
    sp_stmts.push(MirStmt::StoreI64 {
        base: "frame".into(),
        idx: MirOperand::ConstI64(0),
        val: MirOperand::ConstI64(1), // STATE_JOINING
        bounds_proven: true,
    });
    sp_stmts.push(MirStmt::StoreI64 {
        base: "frame".into(),
        idx: MirOperand::ConstI64(3),
        val: MirOperand::ConstI64(1), // child0_io = 1
        bounds_proven: true,
    });
    sp_stmts.push(MirStmt::StoreI64 {
        base: "frame".into(),
        idx: MirOperand::ConstI64(4),
        val: MirOperand::ConstI64(1), // child1_io = 1
        bounds_proven: true,
    });
    emit_out(
        &mut sp_stmts,
        MirOperand::ConstI64(POLL_SPAWN_PAIR),
        arg0,
        arg1,
        MirOperand::Local(bud0),
        MirOperand::Local(bud1),
    );
    blocks.push(MirBlock {
        label: "st_spawn".into(),
        stmts: sp_stmts,
        term: MirTerminator::Return,
    });

    // st_active: dispatch on ev_kind (1=CHILD_OK, 2=CHILD_ERR, 3=CANCEL_ACK)
    blocks.push(MirBlock {
        label: "st_active".into(),
        stmts: vec![],
        term: MirTerminator::BranchCmp {
            lhs: MirOperand::Local("ev_kind".into()),
            cmp: MirCmp::Eq,
            rhs: MirOperand::ConstI64(EV_CHILD_OK),
            then_bb: "ev_ok".into(),
            else_bb: "ev_check_err".into(),
        },
    });
    blocks.push(MirBlock {
        label: "ev_check_err".into(),
        stmts: vec![],
        term: MirTerminator::BranchCmp {
            lhs: MirOperand::Local("ev_kind".into()),
            cmp: MirCmp::Eq,
            rhs: MirOperand::ConstI64(EV_CHILD_ERR),
            then_bb: "ev_err".into(),
            else_bb: "ev_check_ack".into(),
        },
    });
    blocks.push(MirBlock {
        label: "ev_check_ack".into(),
        stmts: vec![],
        term: MirTerminator::BranchCmp {
            lhs: MirOperand::Local("ev_kind".into()),
            cmp: MirCmp::Eq,
            rhs: MirOperand::ConstI64(EV_CANCEL_ACK),
            then_bb: "ev_ack".into(),
            else_bb: "ret_pending".into(),
        },
    });

    // EV_CHILD_OK
    blocks.push(MirBlock {
        label: "ev_ok".into(),
        stmts: vec![],
        term: MirTerminator::BranchCmp {
            lhs: MirOperand::Local("ev_child".into()),
            cmp: MirCmp::Eq,
            rhs: MirOperand::ConstI64(0),
            then_bb: "ev_ok_0".into(),
            else_bb: "ev_ok_1".into(),
        },
    });
    blocks.push(MirBlock {
        label: "ev_ok_0".into(),
        stmts: vec![
            MirStmt::StoreI64 {
                base: "frame".into(),
                idx: MirOperand::ConstI64(slot_a as i64),
                val: MirOperand::Local("ev_val".into()),
                bounds_proven: true,
            },
            MirStmt::StoreI64 {
                base: "frame".into(),
                idx: MirOperand::ConstI64(1),
                val: MirOperand::ConstI64(1),
                bounds_proven: true,
            },
            MirStmt::StoreI64 {
                base: "frame".into(),
                idx: MirOperand::ConstI64(3),
                val: MirOperand::ConstI64(0),
                bounds_proven: true,
            },
        ],
        term: MirTerminator::Jump("check_finish".into()),
    });
    blocks.push(MirBlock {
        label: "ev_ok_1".into(),
        stmts: vec![
            MirStmt::StoreI64 {
                base: "frame".into(),
                idx: MirOperand::ConstI64(slot_b as i64),
                val: MirOperand::Local("ev_val".into()),
                bounds_proven: true,
            },
            MirStmt::StoreI64 {
                base: "frame".into(),
                idx: MirOperand::ConstI64(2),
                val: MirOperand::ConstI64(1),
                bounds_proven: true,
            },
            MirStmt::StoreI64 {
                base: "frame".into(),
                idx: MirOperand::ConstI64(4),
                val: MirOperand::ConstI64(0),
                bounds_proven: true,
            },
        ],
        term: MirTerminator::Jump("check_finish".into()),
    });

    // EV_CHILD_ERR: preserve first root error, mark failing child idle, eagerly cancel active sibling!
    blocks.push(MirBlock {
        label: "ev_err".into(),
        stmts: vec![MirStmt::LoadI64 {
            dst: "err_seen".into(),
            base: "frame".into(),
            idx: MirOperand::ConstI64(5),
            bounds_proven: true,
        }],
        term: MirTerminator::BranchCmp {
            lhs: MirOperand::Local("err_seen".into()),
            cmp: MirCmp::Eq,
            rhs: MirOperand::ConstI64(0),
            then_bb: "ev_err_record".into(),
            else_bb: "ev_err_dispatch".into(),
        },
    });
    blocks.push(MirBlock {
        label: "ev_err_record".into(),
        stmts: vec![
            MirStmt::StoreI64 {
                base: "frame".into(),
                idx: MirOperand::ConstI64(5),
                val: MirOperand::ConstI64(1),
                bounds_proven: true,
            },
            MirStmt::StoreI64 {
                base: "frame".into(),
                idx: MirOperand::ConstI64(6),
                val: MirOperand::Local("ev_val".into()),
                bounds_proven: true,
            },
        ],
        term: MirTerminator::Jump("ev_err_dispatch".into()),
    });
    blocks.push(MirBlock {
        label: "ev_err_dispatch".into(),
        stmts: vec![],
        term: MirTerminator::BranchCmp {
            lhs: MirOperand::Local("ev_child".into()),
            cmp: MirCmp::Eq,
            rhs: MirOperand::ConstI64(0),
            then_bb: "ev_err_0".into(),
            else_bb: "ev_err_1".into(),
        },
    });
    blocks.push(MirBlock {
        label: "ev_err_0".into(),
        stmts: vec![
            MirStmt::StoreI64 {
                base: "frame".into(),
                idx: MirOperand::ConstI64(1),
                val: MirOperand::ConstI64(2),
                bounds_proven: true,
            },
            MirStmt::StoreI64 {
                base: "frame".into(),
                idx: MirOperand::ConstI64(3),
                val: MirOperand::ConstI64(0),
                bounds_proven: true,
            },
            MirStmt::LoadI64 {
                dst: "io1".into(),
                base: "frame".into(),
                idx: MirOperand::ConstI64(4),
                bounds_proven: true,
            },
        ],
        term: MirTerminator::BranchCmp {
            lhs: MirOperand::Local("io1".into()),
            cmp: MirCmp::Ne,
            rhs: MirOperand::ConstI64(0),
            then_bb: "emit_cancel_1".into(),
            else_bb: "check_finish".into(),
        },
    });
    blocks.push(MirBlock {
        label: "ev_err_1".into(),
        stmts: vec![
            MirStmt::StoreI64 {
                base: "frame".into(),
                idx: MirOperand::ConstI64(2),
                val: MirOperand::ConstI64(2),
                bounds_proven: true,
            },
            MirStmt::StoreI64 {
                base: "frame".into(),
                idx: MirOperand::ConstI64(4),
                val: MirOperand::ConstI64(0),
                bounds_proven: true,
            },
            MirStmt::LoadI64 {
                dst: "io0".into(),
                base: "frame".into(),
                idx: MirOperand::ConstI64(3),
                bounds_proven: true,
            },
        ],
        term: MirTerminator::BranchCmp {
            lhs: MirOperand::Local("io0".into()),
            cmp: MirCmp::Ne,
            rhs: MirOperand::ConstI64(0),
            then_bb: "emit_cancel_0".into(),
            else_bb: "check_finish".into(),
        },
    });

    for (target_idx, bb_name) in [(0i64, "emit_cancel_0"), (1i64, "emit_cancel_1")] {
        let mut cstmts = vec![
            MirStmt::StoreI64 {
                base: "frame".into(),
                idx: MirOperand::ConstI64(0),
                val: MirOperand::ConstI64(2), // STATE_DRAINING_CANCEL
                bounds_proven: true,
            },
            MirStmt::LoadI64 {
                dst: "saved_err".into(),
                base: "frame".into(),
                idx: MirOperand::ConstI64(6),
                bounds_proven: true,
            },
        ];
        emit_out(
            &mut cstmts,
            MirOperand::ConstI64(POLL_CANCEL_CHILD),
            MirOperand::ConstI64(target_idx),
            MirOperand::Local("saved_err".into()),
            MirOperand::ConstI64(0),
            MirOperand::ConstI64(0),
        );
        blocks.push(MirBlock {
            label: bb_name.into(),
            stmts: cstmts,
            term: MirTerminator::Return,
        });
    }

    // EV_CANCEL_ACK: mark cancelled child's I/O acknowledged (0) and recheck completion!
    blocks.push(MirBlock {
        label: "ev_ack".into(),
        stmts: vec![],
        term: MirTerminator::BranchCmp {
            lhs: MirOperand::Local("ev_child".into()),
            cmp: MirCmp::Eq,
            rhs: MirOperand::ConstI64(0),
            then_bb: "ev_ack_0".into(),
            else_bb: "ev_ack_1".into(),
        },
    });
    blocks.push(MirBlock {
        label: "ev_ack_0".into(),
        stmts: vec![
            MirStmt::StoreI64 {
                base: "frame".into(),
                idx: MirOperand::ConstI64(1),
                val: MirOperand::ConstI64(3),
                bounds_proven: true,
            },
            MirStmt::StoreI64 {
                base: "frame".into(),
                idx: MirOperand::ConstI64(3),
                val: MirOperand::ConstI64(0),
                bounds_proven: true,
            },
        ],
        term: MirTerminator::Jump("check_finish".into()),
    });
    blocks.push(MirBlock {
        label: "ev_ack_1".into(),
        stmts: vec![
            MirStmt::StoreI64 {
                base: "frame".into(),
                idx: MirOperand::ConstI64(2),
                val: MirOperand::ConstI64(3),
                bounds_proven: true,
            },
            MirStmt::StoreI64 {
                base: "frame".into(),
                idx: MirOperand::ConstI64(4),
                val: MirOperand::ConstI64(0),
                bounds_proven: true,
            },
        ],
        term: MirTerminator::Jump("check_finish".into()),
    });

    // check_finish: ONLY complete once `child0_io + child1_io == 0` (completion-before-reclaim!)
    blocks.push(MirBlock {
        label: "check_finish".into(),
        stmts: vec![
            MirStmt::LoadI64 {
                dst: "io0".into(),
                base: "frame".into(),
                idx: MirOperand::ConstI64(3),
                bounds_proven: true,
            },
            MirStmt::LoadI64 {
                dst: "io1".into(),
                base: "frame".into(),
                idx: MirOperand::ConstI64(4),
                bounds_proven: true,
            },
            MirStmt::BinOp {
                dst: "io_tot".into(),
                op: MirBinOp::Add,
                lhs: MirOperand::Local("io0".into()),
                rhs: MirOperand::Local("io1".into()),
                nsw: false,
            },
        ],
        term: MirTerminator::BranchCmp {
            lhs: MirOperand::Local("io_tot".into()),
            cmp: MirCmp::Ne,
            rhs: MirOperand::ConstI64(0),
            then_bb: "ret_pending".into(),
            else_bb: "finish_decide".into(),
        },
    });

    // ret_pending
    let mut pend_stmts = Vec::new();
    emit_out(
        &mut pend_stmts,
        MirOperand::ConstI64(POLL_PENDING),
        MirOperand::ConstI64(0),
        MirOperand::ConstI64(0),
        MirOperand::ConstI64(0),
        MirOperand::ConstI64(0),
    );
    blocks.push(MirBlock {
        label: "ret_pending".into(),
        stmts: pend_stmts,
        term: MirTerminator::Return,
    });

    // finish_decide: if err_seen != 0 -> finish_err, else -> finish_ok
    blocks.push(MirBlock {
        label: "finish_decide".into(),
        stmts: vec![MirStmt::LoadI64 {
            dst: "err_seen".into(),
            base: "frame".into(),
            idx: MirOperand::ConstI64(5),
            bounds_proven: true,
        }],
        term: MirTerminator::BranchCmp {
            lhs: MirOperand::Local("err_seen".into()),
            cmp: MirCmp::Ne,
            rhs: MirOperand::ConstI64(0),
            then_bb: "finish_err".into(),
            else_bb: "finish_ok".into(),
        },
    });

    // finish_err
    let mut ferr_stmts = vec![
        MirStmt::StoreI64 {
            base: "frame".into(),
            idx: MirOperand::ConstI64(0),
            val: MirOperand::ConstI64(-1),
            bounds_proven: true,
        },
        MirStmt::LoadI64 {
            dst: "saved_err".into(),
            base: "frame".into(),
            idx: MirOperand::ConstI64(6),
            bounds_proven: true,
        },
    ];
    emit_out(
        &mut ferr_stmts,
        MirOperand::ConstI64(POLL_READY_ERR),
        MirOperand::Local("saved_err".into()),
        MirOperand::ConstI64(0),
        MirOperand::ConstI64(0),
        MirOperand::ConstI64(0),
    );
    blocks.push(MirBlock {
        label: "finish_err".into(),
        stmts: ferr_stmts,
        term: MirTerminator::Return,
    });

    // finish_ok: execute post_lets + tail expression, mark state = -1, emit POLL_READY_OK
    let mut fok_stmts = Vec::new();
    for (name, expr) in &post_lets {
        let val = eval_frame_expr(
            expr,
            &slot_map,
            &mut poll_locals,
            &mut fok_stmts,
            &mut tmp_id,
        )?;
        let slot = slot_map[name];
        fok_stmts.push(MirStmt::StoreI64 {
            base: "frame".into(),
            idx: MirOperand::ConstI64(slot as i64),
            val,
            bounds_proven: true,
        });
    }
    let ret_val = if let Some(tail) = &decl.body.tail
        && !matches!(unwrap_try(tail).kind, ExprKind::AsyncScope { .. })
    {
        eval_frame_expr(
            tail,
            &slot_map,
            &mut poll_locals,
            &mut fok_stmts,
            &mut tmp_id,
        )?
    } else {
        let la = fresh_i64("ra", &mut poll_locals, &mut tmp_id);
        let lb = fresh_i64("rb", &mut poll_locals, &mut tmp_id);
        let sum = fresh_i64("rsum", &mut poll_locals, &mut tmp_id);
        fok_stmts.push(MirStmt::LoadI64 {
            dst: la.clone(),
            base: "frame".into(),
            idx: MirOperand::ConstI64(slot_a as i64),
            bounds_proven: true,
        });
        fok_stmts.push(MirStmt::LoadI64 {
            dst: lb.clone(),
            base: "frame".into(),
            idx: MirOperand::ConstI64(slot_b as i64),
            bounds_proven: true,
        });
        fok_stmts.push(MirStmt::BinOp {
            dst: sum.clone(),
            op: MirBinOp::Add,
            lhs: MirOperand::Local(la),
            rhs: MirOperand::Local(lb),
            nsw: false,
        });
        MirOperand::Local(sum)
    };
    fok_stmts.push(MirStmt::StoreI64 {
        base: "frame".into(),
        idx: MirOperand::ConstI64(0),
        val: MirOperand::ConstI64(-1),
        bounds_proven: true,
    });
    emit_out(
        &mut fok_stmts,
        MirOperand::ConstI64(POLL_READY_OK),
        ret_val,
        MirOperand::ConstI64(0),
        MirOperand::ConstI64(0),
        MirOperand::ConstI64(0),
    );
    blocks.push(MirBlock {
        label: "finish_ok".into(),
        stmts: fok_stmts,
        term: MirTerminator::Return,
    });

    // st_done: already completed guard
    let mut done_stmts = Vec::new();
    emit_out(
        &mut done_stmts,
        MirOperand::ConstI64(POLL_READY_ERR),
        MirOperand::ConstI64(ERR_ALREADY_DONE),
        MirOperand::ConstI64(0),
        MirOperand::ConstI64(0),
        MirOperand::ConstI64(0),
    );
    blocks.push(MirBlock {
        label: "st_done".into(),
        stmts: done_stmts,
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
        exported: false,
    };

    let spec = AsyncFrameSpec {
        fn_name,
        init_export,
        poll_export,
        await_points: 1,
        is_scoped: true,
        child_count: 2,
        poll_out_words: 5,
        frame_words,
        frame_bytes,
        slot_map,
    };

    Ok((spec, init_fn, poll_fn))
}

fn lower_sequential_async_fn(decl: &FnDecl) -> Result<(AsyncFrameSpec, MirFn, MirFn), LowerError> {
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
                        return Err(LowerError::new(
                            "async state machine requires identifier let-binding",
                        ));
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
                        op_override: None,
                    });
                    await_count += 1;
                } else if let Some((id, arg)) = blocking_call(value)? {
                    ASYNC_EXTERNS.with(|c| {
                        if let ExprKind::Call { callee, .. } = &value.kind
                            && let ExprKind::Ident(n) = &callee.kind
                        {
                            c.borrow_mut().used.insert(n.clone());
                        }
                    });
                    steps.push(AsyncStep::AwaitLet {
                        bind_name: name,
                        arg_expr: Some(arg),
                        op_override: Some(BLOCKING_OP_BASE + id),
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
            StmtKind::Expr(e) => steps.push(AsyncStep::SyncCall { expr: e }),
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
        exported: false,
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
                op_override,
            } => {
                if op_override.is_none() && await_idx >= BLOCKING_OP_BASE {
                    return Err(LowerError::new(
                        "too many awaits: op codes from 1024 are reserved for `@blocking` calls",
                    ));
                }
                segments.push(AsyncSegment {
                    resume_var: cur_resume_var.take(),
                    sync_steps: cur_sync,
                    yield_info: Some((op_override.unwrap_or(await_idx), *arg_expr)),
                });
                cur_sync = Vec::new();
                cur_resume_var = Some(bind_name.clone());
                if op_override.is_none() {
                    await_idx += 1;
                }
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
                    let slot = *slot_map
                        .get(name)
                        .ok_or_else(|| LowerError::new(format!("unknown async local `{name}`")))?;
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
                AsyncStep::SyncCall { expr } => {
                    eval_frame_expr(expr, &slot_map, &mut poll_locals, &mut stmts, &mut tmp_id)?;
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
        exported: false,
    };

    let spec = AsyncFrameSpec {
        fn_name,
        init_export,
        poll_export,
        await_points: await_count,
        is_scoped: false,
        child_count: 0,
        poll_out_words: 3,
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
            let n = s
                .replace('_', "")
                .parse::<i64>()
                .map_err(|_| LowerError::new(format!("invalid int literal `{s}` in async expr")))?;
            Ok(MirOperand::ConstI64(n))
        }
        ExprKind::Grouped(inner) => eval_frame_expr(inner, slot_map, locals, stmts, tmp_id),
        ExprKind::Ident(name) => {
            let slot = *slot_map.get(name).ok_or_else(|| {
                LowerError::new(format!("unknown variable `{name}` in async state machine"))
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
        ExprKind::Call { callee, args } => {
            // Support `p.remaining()` reading pool budget stored in `p`'s frame slot
            if args.is_empty()
                && let ExprKind::Field { target, name } = &callee.kind
                && name == "remaining"
            {
                return eval_frame_expr(target, slot_map, locals, stmts, tmp_id);
            }
            if let ExprKind::Ident(name) = &callee.kind
                && ASYNC_EXTERNS.with(|c| c.borrow().blocking.contains_key(name))
            {
                return Err(LowerError::new(format!(
                    "`@blocking` extern `{name}` must be the whole initializer of a `let` in an async function so it suspends instead of blocking the executor"
                )));
            }
            if let ExprKind::Ident(name) = &callee.kind
                && let Some(arity) = ASYNC_EXTERNS.with(|c| c.borrow().sigs.get(name).copied())
            {
                if arity != args.len() {
                    return Err(LowerError::new(format!(
                        "FFI call to `{name}` passes {} arguments but the C signature takes {arity}",
                        args.len()
                    )));
                }
                let mut mir_args = Vec::with_capacity(args.len());
                for a in args {
                    let v = eval_frame_expr(&a.expr, slot_map, locals, stmts, tmp_id)?;
                    mir_args.push((v, MirType::I64));
                }
                ASYNC_EXTERNS.with(|c| c.borrow_mut().used.insert(name.clone()));
                if ASYNC_EXTERNS.with(|c| c.borrow().units.contains(name)) {
                    stmts.push(MirStmt::Call {
                        dst: None,
                        callee: crate::lower::ffi_wrapper_name(name).into(),
                        args: mir_args,
                    });
                    return Ok(MirOperand::ConstI64(0));
                }
                let dst = fresh_i64("ffi", locals, tmp_id);
                stmts.push(MirStmt::Call {
                    dst: Some(dst.clone()),
                    callee: crate::lower::ffi_wrapper_name(name).into(),
                    args: mir_args,
                });
                return Ok(MirOperand::Local(dst));
            }
            Err(LowerError::new(format!(
                "unsupported call in async state machine: {:?}",
                expr.kind
            )))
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
        ExprKind::Unary {
            op: UnaryOp::BitNot,
            expr: inner,
        } => {
            let v = eval_frame_expr(inner, slot_map, locals, stmts, tmp_id)?;
            let dst = fresh_i64("bnot", locals, tmp_id);
            stmts.push(MirStmt::BinOp {
                dst: dst.clone(),
                op: MirBinOp::BitXor,
                lhs: v,
                rhs: MirOperand::ConstI64(-1),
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
                BinOp::BitAnd => MirBinOp::BitAnd,
                BinOp::BitOr => MirBinOp::BitOr,
                BinOp::BitXor => MirBinOp::BitXor,
                BinOp::Shl => MirBinOp::Shl,
                BinOp::Shr => MirBinOp::Shr,
                _ => {
                    return Err(LowerError::new(format!(
                        "unsupported binary op `{op:?}` in async state machine"
                    )));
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
        _ => Err(LowerError::new(format!(
            "unsupported expr in async state machine: {:?}",
            expr.kind
        ))),
    }
}
