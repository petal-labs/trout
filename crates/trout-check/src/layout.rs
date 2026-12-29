//! Deterministic target layout, pool capacity model (`layout_of[T](n)`), and Async FutureFrame sizing.

use std::collections::{BTreeMap, BTreeSet};
use trout_syntax::ast::*;

/// Frozen arithmetic profile for LP64, Wasm, and portable dependency metadata.
pub const TARGET_ARITH_PROFILE: &str = "lp64-ieee754-strict-v0.1";

/// Fixed per-slice header overhead (pointer + length metadata) in `@stack` bump pools.
pub const POOL_SLICE_OVERHEAD: u64 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TypeLayout {
    pub size: u64,
    pub align: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructLayoutInfo {
    pub name: String,
    pub size: u64,
    pub align: u64,
    pub fields: Vec<(String, u64, u64)>, // (name, offset, size)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AsyncFrameLayout {
    pub fn_name: String,
    pub state_tag_bytes: u64,
    pub captured_locals: Vec<(String, u64)>,
    pub total_size: u64,
    pub align: u64,
}

pub fn primitive_layout(name: &str) -> Option<TypeLayout> {
    Some(match name {
        "bool" | "i8" | "u8" => TypeLayout { size: 1, align: 1 },
        "i16" | "u16" => TypeLayout { size: 2, align: 2 },
        "i32" | "u32" | "f32" | "char" => TypeLayout { size: 4, align: 4 },
        "usize" | "i64" | "u64" | "f64" => TypeLayout { size: 8, align: 8 },
        "i128" | "u128" => TypeLayout { size: 16, align: 8 },
        "unit" => TypeLayout { size: 0, align: 1 },
        // Standard fat views / pool handles
        "Str" | "Bytes" | "Slice" | "MutSlice" => TypeLayout { size: 16, align: 8 },
        "DetachedHandle" => TypeLayout { size: 16, align: 8 }, // u64 pool_id + u32 idx + u32 gen
        "DetachedSpan" => TypeLayout { size: 16, align: 8 },   // u64 pool_id + u32 off + u32 len
        "DetachedIdx" => TypeLayout { size: 16, align: 8 },    // u64 pool_id + u32 idx + pad
        "SlotPool" | "SlicePool" | "ArenaPool" | "TaskPool" | "StackPool" => {
            TypeLayout { size: 32, align: 8 }
        }
        _ => return None,
    })
}

/// Trout words and pool handles keep their fixed sizes even on Wasm and LLP64.
/// C ABI widths live on the target and are never exposed as Trout primitives.
pub fn primitive_layout_for_target(
    name: &str,
    _target: crate::TargetProfile,
) -> Option<TypeLayout> {
    primitive_layout(name)
}

pub fn align_up(val: u64, align: u64) -> Option<u64> {
    if align <= 1 {
        return Some(val);
    }
    let rem = val % align;
    if rem == 0 {
        Some(val)
    } else {
        val.checked_add(align - rem)
    }
}

/// Deterministic `layout_of[T](n)` bytes required from a `@stack` pool (Spec v0.1 §4.2):
/// `align_up(size_of[T] * n, align_of[T]) + (align_of[T] - 1) + POOL_SLICE_OVERHEAD`.
pub fn layout_of_slice(elem_type: &str, len: u64) -> Option<u64> {
    let tl = primitive_layout(elem_type)?;
    let data = tl.size.checked_mul(len)?;
    let aligned = align_up(data, tl.align)?;
    let max_pad = tl.align.saturating_sub(1);
    aligned
        .checked_add(max_pad)?
        .checked_add(POOL_SLICE_OVERHEAD)
}

pub fn compute_type_layout(
    ty: &TypeExpr,
    known_structs: &BTreeMap<String, StructLayoutInfo>,
) -> TypeLayout {
    match &ty.kind {
        TypeKind::Named { path, member, .. } => {
            if let Some(m) = member {
                return match m.as_str() {
                    "Idx" => TypeLayout { size: 4, align: 4 },
                    "Handle" | "Span" => TypeLayout { size: 8, align: 4 },
                    _ => TypeLayout { size: 8, align: 8 },
                };
            }
            let name = path.last_ident();
            if let Some(p) = primitive_layout(name) {
                p
            } else if let Some(s) = known_structs.get(name) {
                TypeLayout {
                    size: s.size,
                    align: s.align,
                }
            } else if name == "Result" || name == "Option" {
                TypeLayout { size: 24, align: 8 }
            } else {
                TypeLayout { size: 8, align: 8 }
            }
        }
        TypeKind::Array { elem, len } => {
            let el = compute_type_layout(elem, known_structs);
            let n = match &len.kind {
                ExprKind::IntLit(s) => s.replace('_', "").parse::<u64>().unwrap_or(1),
                _ => 1,
            };
            TypeLayout {
                size: el.size.saturating_mul(n),
                align: el.align,
            }
        }
        TypeKind::Tuple(elems) => {
            let mut offset = 0u64;
            let mut max_align = 1u64;
            for e in elems {
                let l = compute_type_layout(e, known_structs);
                max_align = max_align.max(l.align);
                offset = align_up(offset, l.align).unwrap_or(offset) + l.size;
            }
            TypeLayout {
                size: align_up(offset, max_align).unwrap_or(offset),
                align: max_align,
            }
        }
        TypeKind::Dyn(_) => TypeLayout { size: 16, align: 8 }, // fat pointer (data, vtable)
        TypeKind::Fn { .. } => TypeLayout { size: 8, align: 8 },
    }
}

pub fn compute_struct_layout(
    decl: &StructDecl,
    known_structs: &BTreeMap<String, StructLayoutInfo>,
) -> StructLayoutInfo {
    let mut offset = 0u64;
    let mut max_align = 1u64;
    let mut fields = Vec::new();
    for f in &decl.fields {
        let l = compute_type_layout(&f.ty, known_structs);
        max_align = max_align.max(l.align);
        offset = align_up(offset, l.align).unwrap_or(offset);
        fields.push((f.name.clone(), offset, l.size));
        offset += l.size;
    }
    let total = align_up(offset, max_align).unwrap_or(offset);
    StructLayoutInfo {
        name: decl.name.clone(),
        size: total,
        align: max_align,
        fields,
    }
}

/// Computes the concrete `FutureFrame` layout for an `! Async` function by collecting
/// parameters and local bindings whose lifetimes span across `.await` points.
pub fn compute_async_frame_layout(
    fn_decl: &FnDecl,
    known_structs: &BTreeMap<String, StructLayoutInfo>,
    callee_frames: &BTreeMap<String, AsyncFrameLayout>,
) -> AsyncFrameLayout {
    compute_async_frame_layout_inner(fn_decl, known_structs, callee_frames, false)
}

/// Computes the concrete `FutureFrame` layout for an effect-polymorphic `[!E]` function
/// specialized with `! Async` (Spec v0.3). Calls to effect-polymorphic callback parameters
/// act as suspension points so locals live across callback invocations are retained in the frame.
pub fn compute_poly_async_frame_layout(
    fn_decl: &FnDecl,
    known_structs: &BTreeMap<String, StructLayoutInfo>,
    callee_frames: &BTreeMap<String, AsyncFrameLayout>,
) -> AsyncFrameLayout {
    compute_async_frame_layout_inner(fn_decl, known_structs, callee_frames, true)
}

fn poly_async_callback_params(sig: &FnSig) -> BTreeSet<String> {
    let async_capable_vars: BTreeSet<&str> = sig
        .generics
        .iter()
        .filter(|g| g.is_effect && !g.bounds.iter().any(|b| b.last_ident() == "Sync"))
        .map(|g| g.name.as_str())
        .collect();
    let mut out = BTreeSet::new();
    for p in &sig.params {
        if let Param::Named {
            name,
            ty:
                ParamType::Type(TypeExpr {
                    kind: TypeKind::Fn { effects, .. },
                    ..
                }),
            ..
        } = p
            && effects
                .iter()
                .any(|e| e.name == "Async" || async_capable_vars.contains(e.name.as_str()))
        {
            out.insert(name.clone());
        }
    }
    out
}

fn compute_async_frame_layout_inner(
    fn_decl: &FnDecl,
    known_structs: &BTreeMap<String, StructLayoutInfo>,
    callee_frames: &BTreeMap<String, AsyncFrameLayout>,
    poly_async: bool,
) -> AsyncFrameLayout {
    let mut locals: Vec<(String, u64)> = Vec::new();
    let mut total = 8u64; // state discriminant + cancel guard
    let suspend_callbacks = if poly_async {
        poly_async_callback_params(&fn_decl.sig)
    } else {
        BTreeSet::new()
    };

    for p in &fn_decl.sig.params {
        if let Param::Named { name, ty, .. } = p {
            if matches!(
                ty,
                ParamType::Type(TypeExpr {
                    kind: TypeKind::Fn { .. },
                    ..
                })
            ) {
                continue; // zero-size monomorphized callback parameter
            }
            let sz = match ty {
                ParamType::StackPool => 16,
                ParamType::Type(t) => compute_type_layout(t, known_structs).size,
            };
            locals.push((format!("param:{name}"), sz));
            total += align_up(sz, 8).unwrap_or(sz);
        }
    }

    collect_block_await_locals(
        &fn_decl.body,
        known_structs,
        callee_frames,
        &suspend_callbacks,
        &mut locals,
        &mut total,
    );

    let has_direct_async = fn_decl.sig.effects.iter().any(|e| e.name == "Async")
        || fn_decl.sig.generics.iter().any(|g| {
            g.is_effect
                && g.bounds.iter().any(|b| b.last_ident() == "Async")
                && fn_decl.sig.effects.iter().any(|e| e.name == g.name)
        });
    let fn_name = if poly_async && !has_direct_async {
        format!("{}[!Async]", fn_decl.sig.name)
    } else {
        fn_decl.sig.name.clone()
    };

    AsyncFrameLayout {
        fn_name,
        state_tag_bytes: 8,
        captured_locals: locals,
        total_size: align_up(total, 8).unwrap_or(total),
        align: 8,
    }
}

fn collect_block_await_locals(
    blk: &Block,
    known_structs: &BTreeMap<String, StructLayoutInfo>,
    callee_frames: &BTreeMap<String, AsyncFrameLayout>,
    suspend_callbacks: &BTreeSet<String>,
    locals: &mut Vec<(String, u64)>,
    total: &mut u64,
) {
    let has_await_after: Vec<bool> = (0..blk.stmts.len())
        .map(|i| {
            blk.stmts[i..]
                .iter()
                .any(|st| stmt_may_suspend(st, callee_frames, suspend_callbacks))
                || blk
                    .tail
                    .as_ref()
                    .is_some_and(|e| expr_may_suspend(e, callee_frames, suspend_callbacks))
        })
        .collect();

    for (idx, st) in blk.stmts.iter().enumerate() {
        match &st.kind {
            StmtKind::Let {
                pattern, ty, value, ..
            } => {
                if has_await_after[idx] {
                    let sz = ty
                        .as_ref()
                        .map(|t| compute_type_layout(t, known_structs).size)
                        .unwrap_or(8);
                    let label = format!("local:{}", pattern_label(pattern));
                    locals.push((label, sz));
                    *total += align_up(sz, 8).unwrap_or(sz);
                }
                collect_expr_nested_frames(
                    value,
                    known_structs,
                    callee_frames,
                    suspend_callbacks,
                    locals,
                    total,
                );
            }
            StmtKind::Expr(e)
            | StmtKind::Assign { value: e, .. }
            | StmtKind::Pool { value: e, .. } => {
                collect_expr_nested_frames(
                    e,
                    known_structs,
                    callee_frames,
                    suspend_callbacks,
                    locals,
                    total,
                );
            }
        }
    }
    if let Some(tail) = &blk.tail {
        collect_expr_nested_frames(
            tail,
            known_structs,
            callee_frames,
            suspend_callbacks,
            locals,
            total,
        );
    }
}

fn call_has_explicit_async(callee: &Expr) -> bool {
    if let ExprKind::Bracket { items, .. } = &callee.kind {
        return items
            .iter()
            .any(|it| matches!(it, BracketItem::Effect(e) if e.name == "Async"));
    }
    false
}

fn collect_expr_nested_frames(
    expr: &Expr,
    known_structs: &BTreeMap<String, StructLayoutInfo>,
    callee_frames: &BTreeMap<String, AsyncFrameLayout>,
    suspend_callbacks: &BTreeSet<String>,
    locals: &mut Vec<(String, u64)>,
    total: &mut u64,
) {
    match &expr.kind {
        ExprKind::Await(inner) => {
            collect_expr_nested_frames(
                inner,
                known_structs,
                callee_frames,
                suspend_callbacks,
                locals,
                total,
            );
        }
        ExprKind::Try(inner)
        | ExprKind::Grouped(inner)
        | ExprKind::Unary { expr: inner, .. }
        | ExprKind::Cast { expr: inner, .. }
        | ExprKind::Field { target: inner, .. } => {
            collect_expr_nested_frames(
                inner,
                known_structs,
                callee_frames,
                suspend_callbacks,
                locals,
                total,
            );
        }
        ExprKind::Return(Some(inner)) => {
            collect_expr_nested_frames(
                inner,
                known_structs,
                callee_frames,
                suspend_callbacks,
                locals,
                total,
            );
        }
        ExprKind::Closure { body, .. } => {
            collect_expr_nested_frames(
                body,
                known_structs,
                callee_frames,
                suspend_callbacks,
                locals,
                total,
            );
        }
        ExprKind::Binary { lhs, rhs, .. } => {
            collect_expr_nested_frames(
                lhs,
                known_structs,
                callee_frames,
                suspend_callbacks,
                locals,
                total,
            );
            collect_expr_nested_frames(
                rhs,
                known_structs,
                callee_frames,
                suspend_callbacks,
                locals,
                total,
            );
        }
        ExprKind::AsyncScope { body, .. }
        | ExprKind::Block(body)
        | ExprKind::For { body, .. }
        | ExprKind::While { body, .. } => {
            collect_block_await_locals(
                body,
                known_structs,
                callee_frames,
                suspend_callbacks,
                locals,
                total,
            );
        }
        ExprKind::If {
            cond,
            then_branch,
            else_branch,
        } => {
            collect_expr_nested_frames(
                cond,
                known_structs,
                callee_frames,
                suspend_callbacks,
                locals,
                total,
            );
            collect_block_await_locals(
                then_branch,
                known_structs,
                callee_frames,
                suspend_callbacks,
                locals,
                total,
            );
            if let Some(el) = else_branch {
                collect_expr_nested_frames(
                    el,
                    known_structs,
                    callee_frames,
                    suspend_callbacks,
                    locals,
                    total,
                );
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            collect_expr_nested_frames(
                scrutinee,
                known_structs,
                callee_frames,
                suspend_callbacks,
                locals,
                total,
            );
            for arm in arms {
                collect_expr_nested_frames(
                    &arm.body,
                    known_structs,
                    callee_frames,
                    suspend_callbacks,
                    locals,
                    total,
                );
            }
        }
        ExprKind::Tuple(es) | ExprKind::ArrayLit(es) => {
            for e in es {
                collect_expr_nested_frames(
                    e,
                    known_structs,
                    callee_frames,
                    suspend_callbacks,
                    locals,
                    total,
                );
            }
        }
        ExprKind::Call { callee, args } => {
            if let Some(cname) = callee_short_name(callee) {
                let poly_key = format!("{cname}[!Async]");
                if let Some(cf) = callee_frames.get(cname) {
                    locals.push((format!("subframe:{cname}"), cf.total_size));
                    *total += cf.total_size;
                } else if let Some(cf) = callee_frames.get(&poly_key)
                    && (call_has_explicit_async(callee)
                        || args
                            .iter()
                            .any(|a| expr_may_suspend(&a.expr, callee_frames, suspend_callbacks)))
                {
                    locals.push((format!("subframe:{poly_key}"), cf.total_size));
                    *total += cf.total_size;
                }
            }
            for a in args {
                // Passing a named `! Async` function as a callback embeds its FutureFrame too!
                if let Some(arg_fn) = callee_short_name(&a.expr)
                    && !matches!(a.expr.kind, ExprKind::Call { .. })
                    && let Some(cf) = callee_frames.get(arg_fn)
                {
                    locals.push((format!("subframe:{arg_fn}"), cf.total_size));
                    *total += cf.total_size;
                }
                collect_expr_nested_frames(
                    &a.expr,
                    known_structs,
                    callee_frames,
                    suspend_callbacks,
                    locals,
                    total,
                );
            }
        }
        _ => {}
    }
}

fn callee_short_name(expr: &Expr) -> Option<&str> {
    match &expr.kind {
        ExprKind::Ident(s) => Some(s.as_str()),
        ExprKind::Field { name, .. } => Some(name.as_str()),
        ExprKind::Path(p) => Some(p.last_ident()),
        ExprKind::Bracket { target, .. } => callee_short_name(target),
        _ => None,
    }
}

fn pattern_label(pat: &Pattern) -> String {
    match pat {
        Pattern::Ident(s, _) | Pattern::MutIdent(s, _) => s.clone(),
        Pattern::Wildcard(_) => "_".to_string(),
        Pattern::IntLit(v, _) => v.clone(),
        Pattern::BoolLit(b, _) => b.to_string(),
        Pattern::Tuple(ps, _) => format!(
            "({})",
            ps.iter().map(pattern_label).collect::<Vec<_>>().join(",")
        ),
        Pattern::Variant { path, .. } => path.display_str(),
    }
}

fn stmt_may_suspend(
    st: &Stmt,
    callee_frames: &BTreeMap<String, AsyncFrameLayout>,
    suspend_callbacks: &BTreeSet<String>,
) -> bool {
    match &st.kind {
        StmtKind::Let { value, .. }
        | StmtKind::Pool { value, .. }
        | StmtKind::Assign { value, .. }
        | StmtKind::Expr(value) => expr_may_suspend(value, callee_frames, suspend_callbacks),
    }
}

fn expr_may_suspend(
    expr: &Expr,
    callee_frames: &BTreeMap<String, AsyncFrameLayout>,
    suspend_callbacks: &BTreeSet<String>,
) -> bool {
    match &expr.kind {
        ExprKind::Await(_) | ExprKind::AsyncScope { .. } => true,
        ExprKind::Try(e)
        | ExprKind::Grouped(e)
        | ExprKind::Unary { expr: e, .. }
        | ExprKind::Cast { expr: e, .. }
        | ExprKind::Field { target: e, .. }
        | ExprKind::Closure { body: e, .. } => {
            expr_may_suspend(e, callee_frames, suspend_callbacks)
        }
        ExprKind::Return(Some(e)) => expr_may_suspend(e, callee_frames, suspend_callbacks),
        ExprKind::Binary { lhs, rhs, .. } => {
            expr_may_suspend(lhs, callee_frames, suspend_callbacks)
                || expr_may_suspend(rhs, callee_frames, suspend_callbacks)
        }
        ExprKind::Ident(name) => callee_frames.contains_key(name),
        ExprKind::Path(p) => callee_frames.contains_key(p.last_ident()),
        ExprKind::Call { callee, args } => {
            if call_has_explicit_async(callee) {
                return true;
            }
            if let Some(cname) = callee_short_name(callee)
                && (suspend_callbacks.contains(cname) || callee_frames.contains_key(cname))
            {
                return true;
            }
            expr_may_suspend(callee, callee_frames, suspend_callbacks)
                || args
                    .iter()
                    .any(|a| expr_may_suspend(&a.expr, callee_frames, suspend_callbacks))
        }
        ExprKind::Block(b) | ExprKind::For { body: b, .. } | ExprKind::While { body: b, .. } => {
            b.stmts
                .iter()
                .any(|s| stmt_may_suspend(s, callee_frames, suspend_callbacks))
                || b.tail
                    .as_ref()
                    .is_some_and(|e| expr_may_suspend(e, callee_frames, suspend_callbacks))
        }
        ExprKind::If {
            cond,
            then_branch,
            else_branch,
        } => {
            expr_may_suspend(cond, callee_frames, suspend_callbacks)
                || then_branch
                    .stmts
                    .iter()
                    .any(|s| stmt_may_suspend(s, callee_frames, suspend_callbacks))
                || then_branch
                    .tail
                    .as_ref()
                    .is_some_and(|e| expr_may_suspend(e, callee_frames, suspend_callbacks))
                || else_branch
                    .as_ref()
                    .is_some_and(|e| expr_may_suspend(e, callee_frames, suspend_callbacks))
        }
        ExprKind::Match { scrutinee, arms } => {
            expr_may_suspend(scrutinee, callee_frames, suspend_callbacks)
                || arms
                    .iter()
                    .any(|a| expr_may_suspend(&a.body, callee_frames, suspend_callbacks))
        }
        ExprKind::Tuple(es) | ExprKind::ArrayLit(es) => es
            .iter()
            .any(|e| expr_may_suspend(e, callee_frames, suspend_callbacks)),
        _ => false,
    }
}
