//! Deterministic target layout, pool capacity model (`layout_of[T](n)`), and Async FutureFrame sizing.

use std::collections::BTreeMap;
use trout_syntax::ast::*;

/// Canonical v0.1 target arithmetic & ABI layout profile included in every proof cache key.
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
    // Both supported targets use the frozen LP64 arithmetic and pool layout.
    primitive_layout_for_target(name, crate::TargetProfile::LINUX_X64)
}

pub fn primitive_layout_for_target(name: &str, target: crate::TargetProfile) -> Option<TypeLayout> {
    Some(match name {
        "usize" => target.pointer,
        "bool" | "i8" | "u8" => TypeLayout { size: 1, align: 1 },
        "i16" | "u16" => TypeLayout { size: 2, align: 2 },
        "i32" | "u32" | "f32" | "char" => TypeLayout { size: 4, align: 4 },
        "i64" | "u64" | "f64" => TypeLayout { size: 8, align: 8 },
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
    let mut locals: Vec<(String, u64)> = Vec::new();
    let mut total = 8u64; // state discriminant + cancel guard

    for p in &fn_decl.sig.params {
        if let Param::Named { name, ty, .. } = p {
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
        &mut locals,
        &mut total,
    );

    AsyncFrameLayout {
        fn_name: fn_decl.sig.name.clone(),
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
    locals: &mut Vec<(String, u64)>,
    total: &mut u64,
) {
    let has_await_after: Vec<bool> = (0..blk.stmts.len())
        .map(|i| {
            blk.stmts[i..].iter().any(stmt_contains_await)
                || blk.tail.as_ref().is_some_and(|e| expr_contains_await(e))
        })
        .collect();

    for (idx, st) in blk.stmts.iter().enumerate() {
        if let StmtKind::Let {
            pattern, ty, value, ..
        } = &st.kind
        {
            if has_await_after[idx] {
                let sz = ty
                    .as_ref()
                    .map(|t| compute_type_layout(t, known_structs).size)
                    .unwrap_or(8);
                let label = format!("local:{}", pattern_label(pattern));
                locals.push((label, sz));
                *total += align_up(sz, 8).unwrap_or(sz);
            }
            collect_expr_nested_frames(value, known_structs, callee_frames, locals, total);
        } else if let StmtKind::Expr(e) = &st.kind {
            collect_expr_nested_frames(e, known_structs, callee_frames, locals, total);
        }
    }
    if let Some(tail) = &blk.tail {
        collect_expr_nested_frames(tail, known_structs, callee_frames, locals, total);
    }
}

fn collect_expr_nested_frames(
    expr: &Expr,
    known_structs: &BTreeMap<String, StructLayoutInfo>,
    callee_frames: &BTreeMap<String, AsyncFrameLayout>,
    locals: &mut Vec<(String, u64)>,
    total: &mut u64,
) {
    match &expr.kind {
        ExprKind::Await(inner) => {
            if let ExprKind::Call { callee, .. } = &inner.kind
                && let Some(cname) = callee_short_name(callee)
                && let Some(cf) = callee_frames.get(cname)
            {
                locals.push((format!("subframe:{cname}"), cf.total_size));
                *total += cf.total_size;
            }
            collect_expr_nested_frames(inner, known_structs, callee_frames, locals, total);
        }
        ExprKind::Try(inner) | ExprKind::Grouped(inner) | ExprKind::Unary { expr: inner, .. } => {
            collect_expr_nested_frames(inner, known_structs, callee_frames, locals, total);
        }
        ExprKind::AsyncScope { body, .. } | ExprKind::Block(body) => {
            collect_block_await_locals(body, known_structs, callee_frames, locals, total);
        }
        ExprKind::If {
            then_branch,
            else_branch,
            ..
        } => {
            collect_block_await_locals(then_branch, known_structs, callee_frames, locals, total);
            if let Some(el) = else_branch {
                collect_expr_nested_frames(el, known_structs, callee_frames, locals, total);
            }
        }
        ExprKind::Call { callee, args } => {
            if let Some(cname) = callee_short_name(callee)
                && let Some(cf) = callee_frames.get(cname)
            {
                locals.push((format!("subframe:{cname}"), cf.total_size));
                *total += cf.total_size;
            }
            for a in args {
                collect_expr_nested_frames(&a.expr, known_structs, callee_frames, locals, total);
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

fn stmt_contains_await(st: &Stmt) -> bool {
    match &st.kind {
        StmtKind::Let { value, .. }
        | StmtKind::Pool { value, .. }
        | StmtKind::Assign { value, .. }
        | StmtKind::Expr(value) => expr_contains_await(value),
    }
}

fn expr_contains_await(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Await(_) => true,
        ExprKind::Try(e) | ExprKind::Grouped(e) | ExprKind::Unary { expr: e, .. } => {
            expr_contains_await(e)
        }
        ExprKind::Binary { lhs, rhs, .. } => expr_contains_await(lhs) || expr_contains_await(rhs),
        ExprKind::Call { callee, args } => {
            expr_contains_await(callee) || args.iter().any(|a| expr_contains_await(&a.expr))
        }
        ExprKind::Block(b) | ExprKind::AsyncScope { body: b, .. } => {
            b.stmts.iter().any(stmt_contains_await)
                || b.tail.as_ref().is_some_and(|e| expr_contains_await(e))
        }
        ExprKind::If {
            cond,
            then_branch,
            else_branch,
        } => {
            expr_contains_await(cond)
                || then_branch.stmts.iter().any(stmt_contains_await)
                || then_branch
                    .tail
                    .as_ref()
                    .is_some_and(|e| expr_contains_await(e))
                || else_branch.as_ref().is_some_and(|e| expr_contains_await(e))
        }
        _ => false,
    }
}
