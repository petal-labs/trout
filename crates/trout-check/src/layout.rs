//! Deterministic target layout, pool capacity model (`layout_of[T](n)`), and Async FutureFrame sizing.

use std::collections::{BTreeMap, BTreeSet};
use trout_syntax::ast::*;

/// Frozen arithmetic profile for LP64, Wasm, and portable dependency metadata.
pub const TARGET_ARITH_PROFILE: &str = "lp64-ieee754-strict-v0.1";

/// Fixed per-slice header overhead (pointer + length metadata) in `@stack` bump pools.
pub const POOL_SLICE_OVERHEAD: u64 = 16;

/// Platform-enforced upper bound on a single homogeneous dynamic task group's capacity.
pub const MAX_TASK_GROUP_CAPACITY: u64 = 65_536;

/// Fixed `TroutStackPool` header embedded in a coroutine frame (`base`, `cap`, `used` = 3 words).
pub const COROUTINE_POOL_HEADER_BYTES: u64 = 24;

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
    pub child_pool_bytes: u64,
    pub total_size: u64,
    pub align: u64,
}

/// Complete, overflow-checked memory budget breakdown for a bounded homogeneous `TaskGroup`
/// on a specific target profile (`wasm32` vs 64-bit native).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskMemoryBudget {
    pub target_triple: &'static str,
    pub pointer_bytes: u64,
    pub capacity: u64,
    /// Compiler-generated per-slot coroutine frame bytes (header + params/spills + lifted child pools).
    pub frame_bytes_per_slot: u64,
    /// Portion of `frame_bytes_per_slot` reserved for disjoint child `StackPool::fixed(...)` pools.
    pub child_pool_bytes_per_slot: u64,
    /// Frame alignment in bytes.
    pub frame_align: u64,
    /// Per-slot runtime bookkeeping (`GroupSlot` + bounded ring-queue entries for free/ready/completion/cancel).
    pub runtime_slot_bytes: u64,
    /// Total per-slot reservation (`frame_bytes_per_slot + runtime_slot_bytes`).
    pub total_per_slot_bytes: u64,
    /// Shared per-group runtime overhead (`TaskGroupRuntime` header + producer `Task` + queue headers).
    pub shared_group_bytes: u64,
    /// Exact backing `frames: StackPool` bytes required (`capacity * frame_bytes_per_slot`).
    pub total_frames_pool_bytes: u64,
    /// Exact runtime bookkeeping bytes (`shared_group_bytes + capacity * runtime_slot_bytes`).
    pub total_runtime_bytes: u64,
    /// Total task-owned memory (`total_frames_pool_bytes + total_runtime_bytes`).
    pub total_budget_bytes: u64,
}

/// Separately bounded external host resources not stored inside Trout's task coroutine frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExternalResourceBudgets {
    /// OS-managed TCP/Unix socket kernel send+recv buffers per live connection (estimate/bound).
    pub socket_kernel_buffer_bytes_per_conn: u64,
    /// TLS 1.3 session state and record buffers (`rustls::ServerConnection`) per live TLS connection.
    pub tls_session_bytes_per_conn: u64,
    /// Native OS worker thread stack reservation per worker (`0` in single-thread P0/default mode).
    pub worker_os_stack_bytes_per_thread: u64,
}

impl ExternalResourceBudgets {
    /// Published conservative reference bounds for capacity planning (e.g. 256-connection servers).
    pub const STANDARD_SERVER: Self = Self {
        socket_kernel_buffer_bytes_per_conn: 64 * 1024,
        tls_session_bytes_per_conn: 48 * 1024,
        worker_os_stack_bytes_per_thread: 2 * 1024 * 1024,
    };

    /// Computes total external host bytes for `connections` TCP/TLS peers and `worker_threads` OS threads.
    pub fn total_bytes(&self, connections: u64, tls: bool, worker_threads: u64) -> Option<u64> {
        let per_conn = if tls {
            self.socket_kernel_buffer_bytes_per_conn
                .checked_add(self.tls_session_bytes_per_conn)?
        } else {
            self.socket_kernel_buffer_bytes_per_conn
        };
        let conn_bytes = per_conn.checked_mul(connections)?;
        let thread_bytes = self
            .worker_os_stack_bytes_per_thread
            .checked_mul(worker_threads)?;
        conn_bytes.checked_add(thread_bytes)
    }
}

/// Per-slot runtime bookkeeping bytes (`GroupSlot` + 4 bounded ring-queue slots) for `target`.
/// 32-bit Wasm uses 4-byte native pointers/usize; 64-bit native targets use 8-byte pointers/usize.
pub fn runtime_slot_bytes_for_target(target: crate::TargetProfile) -> u64 {
    if target.pointer.size <= 4 {
        // 32-bit target (wasm32): compact 4-byte pointer/usize GroupSlot + Option<u32> (8) + 3 * Option<SlotId> (36).
        240
    } else {
        // 64-bit target (Linux/macOS/Windows x64/arm64): GroupSlot (360) + Option<u32> (8) + 3 * Option<SlotId> (36).
        // Matches `trout_runtime::runtime_slot_bookkeeping_bytes()` on 64-bit hosts.
        404
    }
}

/// Fixed shared per-group runtime overhead (`TaskGroupRuntime` header + producer `Task` + queue headers)
/// independent of slot capacity, parameterized by `target` pointer width.
pub fn shared_group_bytes_for_target(target: crate::TargetProfile) -> u64 {
    if target.pointer.size <= 4 { 528 } else { 864 }
}

/// Computes the complete, overflow-checked `TaskMemoryBudget` for a task group with `capacity`
/// slots executing a worker whose frame layout is `frame` on `target`.
/// Returns `None` if `capacity` is out of range (`0` or `> MAX_TASK_GROUP_CAPACITY`) or any
/// alignment, multiplication, or addition overflows `u64` / `i64::MAX`.
pub fn compute_task_group_budget(
    frame: &AsyncFrameLayout,
    capacity: u64,
    target: crate::TargetProfile,
) -> Option<TaskMemoryBudget> {
    if capacity == 0 || capacity > MAX_TASK_GROUP_CAPACITY {
        return None;
    }
    let frame_align = frame.align.max(8);
    let frame_bytes_per_slot = align_up(frame.total_size.max(8), frame_align)?;
    let runtime_slot_bytes = runtime_slot_bytes_for_target(target);
    let shared_group_bytes = shared_group_bytes_for_target(target);
    let total_per_slot_bytes = frame_bytes_per_slot.checked_add(runtime_slot_bytes)?;
    let total_frames_pool_bytes = capacity.checked_mul(frame_bytes_per_slot)?;
    let runtime_slots_total = capacity.checked_mul(runtime_slot_bytes)?;
    let total_runtime_bytes = shared_group_bytes.checked_add(runtime_slots_total)?;
    let total_budget_bytes = total_frames_pool_bytes.checked_add(total_runtime_bytes)?;
    // Enforce signed i64 representability for Trout's `i64` budget APIs and runtime FFI.
    if i64::try_from(total_budget_bytes).is_err() {
        return None;
    }
    Some(TaskMemoryBudget {
        target_triple: target.triple,
        pointer_bytes: target.pointer.size,
        capacity,
        frame_bytes_per_slot,
        child_pool_bytes_per_slot: frame.child_pool_bytes,
        frame_align,
        runtime_slot_bytes,
        total_per_slot_bytes,
        shared_group_bytes,
        total_frames_pool_bytes,
        total_runtime_bytes,
        total_budget_bytes,
    })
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

/// Overflow-checked target-aware type layout.
/// Returns `None` if array multiplication, field padding, or total alignment overflows `u64`.
pub fn compute_type_layout_checked(
    ty: &TypeExpr,
    known_structs: &BTreeMap<String, StructLayoutInfo>,
    target: crate::TargetProfile,
) -> Option<TypeLayout> {
    match &ty.kind {
        TypeKind::Named { path, member, .. } => {
            if let Some(m) = member {
                return Some(match m.as_str() {
                    "Idx" => TypeLayout { size: 4, align: 4 },
                    "Handle" | "Span" => TypeLayout { size: 8, align: 4 },
                    _ => TypeLayout { size: 8, align: 8 },
                });
            }
            let key = path.owner_key();
            let name = key.as_ref();
            if let Some(p) = primitive_layout_for_target(name, target) {
                Some(p)
            } else if let Some(s) = known_structs.get(name) {
                Some(TypeLayout {
                    size: s.size,
                    align: s.align,
                })
            } else if name == "Result" || name == "Option" {
                Some(TypeLayout { size: 24, align: 8 })
            } else {
                Some(TypeLayout { size: 8, align: 8 })
            }
        }
        TypeKind::Array { elem, len } => {
            let el = compute_type_layout_checked(elem, known_structs, target)?;
            let n = match &len.kind {
                ExprKind::IntLit(s) => s.replace('_', "").parse::<u64>().ok()?,
                _ => 1,
            };
            let stride = align_up(el.size, el.align)?;
            let total = stride.checked_mul(n)?;
            Some(TypeLayout {
                size: total,
                align: el.align,
            })
        }
        TypeKind::Tuple(elems) => {
            let mut offset = 0u64;
            let mut max_align = 1u64;
            for e in elems {
                let l = compute_type_layout_checked(e, known_structs, target)?;
                max_align = max_align.max(l.align);
                let aligned = align_up(offset, l.align)?;
                offset = aligned.checked_add(l.size)?;
            }
            let total = align_up(offset, max_align)?;
            Some(TypeLayout {
                size: total,
                align: max_align,
            })
        }
        TypeKind::Dyn(_) => Some(TypeLayout {
            size: target.pointer.size.checked_mul(2)?,
            align: target.pointer.align,
        }),
        TypeKind::Fn { .. } => Some(target.pointer),
    }
}

pub fn compute_type_layout(
    ty: &TypeExpr,
    known_structs: &BTreeMap<String, StructLayoutInfo>,
) -> TypeLayout {
    compute_type_layout_checked(ty, known_structs, crate::TargetProfile::LINUX_X64)
        .unwrap_or(TypeLayout { size: 8, align: 8 })
}

/// Overflow-checked target-aware struct layout. Returns `None` on size/alignment overflow.
pub fn compute_struct_layout_checked(
    decl: &StructDecl,
    known_structs: &BTreeMap<String, StructLayoutInfo>,
    target: crate::TargetProfile,
) -> Option<StructLayoutInfo> {
    let mut offset = 0u64;
    let mut max_align = 1u64;
    let mut fields = Vec::with_capacity(decl.fields.len());
    for f in &decl.fields {
        let l = compute_type_layout_checked(&f.ty, known_structs, target)?;
        max_align = max_align.max(l.align);
        offset = align_up(offset, l.align)?;
        fields.push((f.name.clone(), offset, l.size));
        offset = offset.checked_add(l.size)?;
    }
    let total = align_up(offset, max_align)?;
    Some(StructLayoutInfo {
        name: decl.name.clone(),
        size: total,
        align: max_align,
        fields,
    })
}

pub fn compute_struct_layout(
    decl: &StructDecl,
    known_structs: &BTreeMap<String, StructLayoutInfo>,
) -> StructLayoutInfo {
    compute_struct_layout_checked(decl, known_structs, crate::TargetProfile::LINUX_X64)
        .unwrap_or_else(|| StructLayoutInfo {
            name: decl.name.clone(),
            size: 0,
            align: 1,
            fields: Vec::new(),
        })
}

/// Computes the concrete `FutureFrame` layout for an `! Async` function by collecting
/// parameters, local bindings whose lifetimes span `.await` points, nested async subframes,
/// and disjoint child `StackPool::fixed(N)` reservations lifted into the frame.
pub fn compute_async_frame_layout(
    fn_decl: &FnDecl,
    known_structs: &BTreeMap<String, StructLayoutInfo>,
    callee_frames: &BTreeMap<String, AsyncFrameLayout>,
) -> AsyncFrameLayout {
    compute_async_frame_layout_for_target(
        fn_decl,
        known_structs,
        callee_frames,
        crate::TargetProfile::LINUX_X64,
        false,
    )
    .unwrap_or(AsyncFrameLayout {
        fn_name: fn_decl.sig.name.clone(),
        state_tag_bytes: 8,
        captured_locals: Vec::new(),
        child_pool_bytes: 0,
        total_size: 8,
        align: 8,
    })
}

/// Target-aware, overflow-checked `FutureFrame` layout calculation for both 32-bit Wasm
/// and 64-bit native targets.
pub fn compute_async_frame_layout_for_target(
    fn_decl: &FnDecl,
    known_structs: &BTreeMap<String, StructLayoutInfo>,
    callee_frames: &BTreeMap<String, AsyncFrameLayout>,
    target: crate::TargetProfile,
    poly_async: bool,
) -> Option<AsyncFrameLayout> {
    compute_async_frame_layout_inner(
        fn_decl,
        known_structs,
        callee_frames,
        target,
        poly_async,
        &BTreeMap::new(),
    )
}

/// Computes the concrete `FutureFrame` layout for an effect-polymorphic `[!E]` function
/// specialized with `! Async` (Spec v0.3). Calls to effect-polymorphic callback parameters
/// act as suspension points so locals live across callback invocations are retained in the frame.
pub fn compute_poly_async_frame_layout(
    fn_decl: &FnDecl,
    known_structs: &BTreeMap<String, StructLayoutInfo>,
    callee_frames: &BTreeMap<String, AsyncFrameLayout>,
) -> AsyncFrameLayout {
    compute_async_frame_layout_for_target(
        fn_decl,
        known_structs,
        callee_frames,
        crate::TargetProfile::LINUX_X64,
        true,
    )
    .unwrap_or(AsyncFrameLayout {
        fn_name: format!("{}[!Async]", fn_decl.sig.name),
        state_tag_bytes: 8,
        captured_locals: Vec::new(),
        child_pool_bytes: 0,
        total_size: 8,
        align: 8,
    })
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

/// Evaluates a constant non-negative integer expression inside `StackPool::fixed(N)`.
fn eval_fixed_pool_bytes(expr: &Expr) -> Option<u64> {
    match &expr.kind {
        ExprKind::Call { callee, args } if args.len() == 1 => {
            let is_fixed_stack_pool = matches!(
                &callee.kind,
                ExprKind::Path(p) if p.display_str() == "StackPool::fixed"
            );
            if !is_fixed_stack_pool {
                return None;
            }
            eval_const_size_expr(&args[0].expr)
        }
        _ => None,
    }
}

fn eval_const_size_expr(expr: &Expr) -> Option<u64> {
    match &expr.kind {
        ExprKind::IntLit(s) => s.replace('_', "").parse::<u64>().ok(),
        ExprKind::Grouped(inner) => eval_const_size_expr(inner),
        ExprKind::Binary { op, lhs, rhs } => {
            let l = eval_const_size_expr(lhs)?;
            let r = eval_const_size_expr(rhs)?;
            match op {
                BinOp::Add => l.checked_add(r),
                BinOp::Sub => l.checked_sub(r),
                BinOp::Mul => l.checked_mul(r),
                BinOp::Div => l.checked_div(r),
                _ => None,
            }
        }
        _ => None,
    }
}

struct FrameAcc<'a> {
    targets: &'a BTreeMap<usize, String>,
    known_structs: &'a BTreeMap<String, StructLayoutInfo>,
    callee_frames: &'a BTreeMap<String, AsyncFrameLayout>,
    suspend_callbacks: &'a BTreeSet<String>,
    target: crate::TargetProfile,
    locals: Vec<(String, u64)>,
    child_pool_bytes: u64,
    total: u64,
    max_align: u64,
}

impl FrameAcc<'_> {
    fn add_slot(&mut self, label: String, size: u64, align: u64) -> Option<()> {
        let slot_align = align.max(8);
        self.max_align = self.max_align.max(slot_align);
        let padded = align_up(size, 8)?;
        self.total = self.total.checked_add(padded)?;
        self.locals.push((label, size));
        Some(())
    }

    fn add_child_pool(&mut self, name: &str, cap_bytes: u64) -> Option<()> {
        let arena_bytes = align_up(cap_bytes.max(8), 8)?;
        let pool_total = COROUTINE_POOL_HEADER_BYTES.checked_add(arena_bytes)?;
        self.child_pool_bytes = self.child_pool_bytes.checked_add(pool_total)?;
        self.total = self.total.checked_add(pool_total)?;
        self.locals.push((format!("pool:{name}"), pool_total));
        Some(())
    }
}

pub(crate) fn compute_async_frame_layout_inner(
    fn_decl: &FnDecl,
    known_structs: &BTreeMap<String, StructLayoutInfo>,
    callee_frames: &BTreeMap<String, AsyncFrameLayout>,
    target: crate::TargetProfile,
    poly_async: bool,
    targets: &BTreeMap<usize, String>,
) -> Option<AsyncFrameLayout> {
    let suspend_callbacks = if poly_async {
        poly_async_callback_params(&fn_decl.sig)
    } else {
        BTreeSet::new()
    };
    let mut acc = FrameAcc {
        known_structs,
        targets,
        callee_frames,
        suspend_callbacks: &suspend_callbacks,
        target,
        locals: Vec::new(),
        child_pool_bytes: 0,
        total: 8, // state discriminant + cancel guard
        max_align: 8,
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
            let (sz, al) = match ty {
                ParamType::StackPool => (16, 8),
                ParamType::Type(t) => {
                    let tl = compute_type_layout_checked(t, known_structs, target)?;
                    (tl.size, tl.align)
                }
            };
            acc.add_slot(format!("param:{name}"), sz, al)?;
        }
    }

    collect_block_await_locals(&fn_decl.body, &mut acc)?;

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

    let total_size = align_up(acc.total, acc.max_align)?;
    Some(AsyncFrameLayout {
        fn_name,
        state_tag_bytes: 8,
        captured_locals: acc.locals,
        child_pool_bytes: acc.child_pool_bytes,
        total_size,
        align: acc.max_align,
    })
}

fn collect_block_await_locals(blk: &Block, acc: &mut FrameAcc<'_>) -> Option<()> {
    let has_await_after: Vec<bool> = (0..blk.stmts.len())
        .map(|i| {
            blk.stmts[i..].iter().any(|st| {
                stmt_may_suspend(st, acc.callee_frames, acc.suspend_callbacks, acc.targets)
            }) || blk.tail.as_ref().is_some_and(|e| {
                expr_may_suspend(e, acc.callee_frames, acc.suspend_callbacks, acc.targets)
            })
        })
        .collect();

    for (idx, st) in blk.stmts.iter().enumerate() {
        match &st.kind {
            StmtKind::Let {
                pattern, ty, value, ..
            } => {
                if has_await_after[idx] {
                    let (sz, al) = match ty {
                        Some(t) => {
                            let tl = compute_type_layout_checked(t, acc.known_structs, acc.target)?;
                            (tl.size, tl.align)
                        }
                        None => (8, 8),
                    };
                    acc.add_slot(format!("local:{}", pattern_label(pattern)), sz, al)?;
                }
                collect_expr_nested_frames(value, acc)?;
            }
            StmtKind::Pool { name, value, .. } => {
                if let Some(cap_bytes) = eval_fixed_pool_bytes(value) {
                    acc.add_child_pool(name, cap_bytes)?;
                }
                collect_expr_nested_frames(value, acc)?;
            }
            StmtKind::Expr(e) | StmtKind::Assign { value: e, .. } => {
                collect_expr_nested_frames(e, acc)?;
            }
        }
    }
    if let Some(tail) = &blk.tail {
        collect_expr_nested_frames(tail, acc)?;
    }
    Some(())
}

fn call_has_explicit_async(callee: &Expr) -> bool {
    if let ExprKind::Bracket { items, .. } = &callee.kind {
        return items
            .iter()
            .any(|it| matches!(it, BracketItem::Effect(e) if e.name == "Async"));
    }
    false
}

fn collect_expr_nested_frames(expr: &Expr, acc: &mut FrameAcc<'_>) -> Option<()> {
    match &expr.kind {
        ExprKind::Await(inner)
        | ExprKind::Try(inner)
        | ExprKind::Grouped(inner)
        | ExprKind::Unary { expr: inner, .. }
        | ExprKind::Cast { expr: inner, .. }
        | ExprKind::Field { target: inner, .. }
        | ExprKind::Closure { body: inner, .. } => collect_expr_nested_frames(inner, acc)?,
        ExprKind::Return(Some(inner)) => collect_expr_nested_frames(inner, acc)?,
        ExprKind::Binary { lhs, rhs, .. } => {
            collect_expr_nested_frames(lhs, acc)?;
            collect_expr_nested_frames(rhs, acc)?;
        }
        ExprKind::AsyncScope { body, .. }
        | ExprKind::Block(body)
        | ExprKind::For { body, .. }
        | ExprKind::While { body, .. } => collect_block_await_locals(body, acc)?,
        ExprKind::If {
            cond,
            then_branch,
            else_branch,
        } => {
            collect_expr_nested_frames(cond, acc)?;
            collect_block_await_locals(then_branch, acc)?;
            if let Some(el) = else_branch {
                collect_expr_nested_frames(el, acc)?;
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            collect_expr_nested_frames(scrutinee, acc)?;
            for arm in arms {
                collect_expr_nested_frames(&arm.body, acc)?;
            }
        }
        ExprKind::Tuple(es) | ExprKind::ArrayLit(es) => {
            for e in es {
                collect_expr_nested_frames(e, acc)?;
            }
        }
        ExprKind::Call { callee, args } => {
            if let Some(cname) = acc
                .targets
                .get(&callee.span.start)
                .map(|s| s.as_str().into())
                .or_else(|| callee_path(callee))
            {
                let poly_key = format!("{cname}[!Async]");
                if let Some(cf) = acc.callee_frames.get(cname.as_ref()) {
                    acc.child_pool_bytes = acc.child_pool_bytes.checked_add(cf.child_pool_bytes)?;
                    acc.add_slot(format!("subframe:{cname}"), cf.total_size, cf.align)?;
                } else if let Some(cf) = acc.callee_frames.get(&poly_key)
                    && (call_has_explicit_async(callee)
                        || args.iter().any(|a| {
                            expr_may_suspend(
                                &a.expr,
                                acc.callee_frames,
                                acc.suspend_callbacks,
                                acc.targets,
                            )
                        }))
                {
                    acc.child_pool_bytes = acc.child_pool_bytes.checked_add(cf.child_pool_bytes)?;
                    acc.add_slot(format!("subframe:{poly_key}"), cf.total_size, cf.align)?;
                }
            }
            for a in args {
                // Passing a named `! Async` function as a callback embeds its FutureFrame too!
                if let Some(arg_fn) = callee_path(&a.expr)
                    && !matches!(a.expr.kind, ExprKind::Call { .. })
                    && let Some(cf) = acc.callee_frames.get(arg_fn.as_ref())
                {
                    acc.child_pool_bytes = acc.child_pool_bytes.checked_add(cf.child_pool_bytes)?;
                    acc.add_slot(format!("subframe:{arg_fn}"), cf.total_size, cf.align)?;
                }
                collect_expr_nested_frames(&a.expr, acc)?;
            }
        }
        _ => {}
    }
    Some(())
}

pub(crate) fn callee_path(expr: &Expr) -> Option<std::borrow::Cow<'_, str>> {
    match &expr.kind {
        ExprKind::Ident(s) => Some(s.as_str().into()),
        ExprKind::Path(p) => Some(p.owner_key()),
        ExprKind::Bracket { target, .. } => callee_path(target),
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
    targets: &BTreeMap<usize, String>,
) -> bool {
    match &st.kind {
        StmtKind::Let { value, .. }
        | StmtKind::Pool { value, .. }
        | StmtKind::Assign { value, .. }
        | StmtKind::Expr(value) => {
            expr_may_suspend(value, callee_frames, suspend_callbacks, targets)
        }
    }
}

fn expr_may_suspend(
    expr: &Expr,
    callee_frames: &BTreeMap<String, AsyncFrameLayout>,
    suspend_callbacks: &BTreeSet<String>,
    targets: &BTreeMap<usize, String>,
) -> bool {
    match &expr.kind {
        ExprKind::Await(_) | ExprKind::AsyncScope { .. } => true,
        ExprKind::Try(e)
        | ExprKind::Grouped(e)
        | ExprKind::Unary { expr: e, .. }
        | ExprKind::Cast { expr: e, .. }
        | ExprKind::Field { target: e, .. }
        | ExprKind::Closure { body: e, .. } => {
            expr_may_suspend(e, callee_frames, suspend_callbacks, targets)
        }
        ExprKind::Return(Some(e)) => expr_may_suspend(e, callee_frames, suspend_callbacks, targets),
        ExprKind::Binary { lhs, rhs, .. } => {
            expr_may_suspend(lhs, callee_frames, suspend_callbacks, targets)
                || expr_may_suspend(rhs, callee_frames, suspend_callbacks, targets)
        }
        ExprKind::Ident(name) => callee_frames.contains_key(name),
        ExprKind::Path(p) => callee_frames.contains_key(p.owner_key().as_ref()),
        ExprKind::Call { callee, args } => {
            if call_has_explicit_async(callee) {
                return true;
            }
            if let Some(cname) = targets
                .get(&callee.span.start)
                .map(|s| s.as_str().into())
                .or_else(|| callee_path(callee))
                && (suspend_callbacks.contains(cname.as_ref())
                    || callee_frames.contains_key(cname.as_ref()))
            {
                return true;
            }
            expr_may_suspend(callee, callee_frames, suspend_callbacks, targets)
                || args
                    .iter()
                    .any(|a| expr_may_suspend(&a.expr, callee_frames, suspend_callbacks, targets))
        }
        ExprKind::Block(b) | ExprKind::For { body: b, .. } | ExprKind::While { body: b, .. } => {
            b.stmts
                .iter()
                .any(|s| stmt_may_suspend(s, callee_frames, suspend_callbacks, targets))
                || b.tail
                    .as_ref()
                    .is_some_and(|e| expr_may_suspend(e, callee_frames, suspend_callbacks, targets))
        }
        ExprKind::If {
            cond,
            then_branch,
            else_branch,
        } => {
            expr_may_suspend(cond, callee_frames, suspend_callbacks, targets)
                || then_branch
                    .stmts
                    .iter()
                    .any(|s| stmt_may_suspend(s, callee_frames, suspend_callbacks, targets))
                || then_branch
                    .tail
                    .as_ref()
                    .is_some_and(|e| expr_may_suspend(e, callee_frames, suspend_callbacks, targets))
                || else_branch
                    .as_ref()
                    .is_some_and(|e| expr_may_suspend(e, callee_frames, suspend_callbacks, targets))
        }
        ExprKind::Match { scrutinee, arms } => {
            expr_may_suspend(scrutinee, callee_frames, suspend_callbacks, targets)
                || arms
                    .iter()
                    .any(|a| expr_may_suspend(&a.body, callee_frames, suspend_callbacks, targets))
        }
        ExprKind::Tuple(es) | ExprKind::ArrayLit(es) => es
            .iter()
            .any(|e| expr_may_suspend(e, callee_frames, suspend_callbacks, targets)),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use trout_syntax::parse_source;

    #[test]
    fn target_aware_task_group_budgets_distinguish_wasm32_and_native64() {
        let src = r#"
fn helper(x: i64) -> i64 ! Async {
    let keep: [u64; 4] = [x as u64, 1, 2, 3]
    let _ = sleep(1).await
    keep[0] as i64
}

fn worker(x: i64) -> i64 ! Async {
    pool scratch = StackPool::fixed(1024 + 512)
    let r = helper(x).await
    r
}
"#;
        let ast = parse_source(src).unwrap();
        let fns: BTreeMap<String, &FnDecl> = ast
            .items
            .iter()
            .filter_map(|it| match &it.kind {
                TopItemKind::Fn(f) => Some((f.sig.name.clone(), f)),
                _ => None,
            })
            .collect();
        let structs = BTreeMap::new();
        let mut callees_64 = BTreeMap::new();
        let h64 = compute_async_frame_layout_for_target(
            fns["helper"],
            &structs,
            &callees_64,
            crate::TargetProfile::LINUX_X64,
            false,
        )
        .unwrap();
        callees_64.insert("helper".into(), h64.clone());
        let w64 = compute_async_frame_layout_for_target(
            fns["worker"],
            &structs,
            &callees_64,
            crate::TargetProfile::LINUX_X64,
            false,
        )
        .unwrap();

        assert_eq!(w64.child_pool_bytes, COROUTINE_POOL_HEADER_BYTES + 1536);
        assert!(w64.total_size >= h64.total_size + w64.child_pool_bytes);

        let b64 = compute_task_group_budget(&w64, 64, crate::TargetProfile::LINUX_X64).unwrap();
        let b32 = compute_task_group_budget(&w64, 64, crate::TargetProfile::WASM32_WASIP1).unwrap();
        let bwin = compute_task_group_budget(&w64, 64, crate::TargetProfile::WINDOWS_X64).unwrap();

        assert_eq!(b64.pointer_bytes, 8);
        assert_eq!(b32.pointer_bytes, 4);
        assert_eq!(b64.runtime_slot_bytes, bwin.runtime_slot_bytes);
        assert!(b32.runtime_slot_bytes < b64.runtime_slot_bytes);
        assert!(b32.shared_group_bytes < b64.shared_group_bytes);
        assert_eq!(b64.total_frames_pool_bytes, 64 * b64.frame_bytes_per_slot);
        assert_eq!(
            b64.total_runtime_bytes,
            b64.shared_group_bytes + 64 * b64.runtime_slot_bytes
        );
        assert_eq!(
            b64.total_budget_bytes,
            b64.total_frames_pool_bytes + b64.total_runtime_bytes
        );
    }

    #[test]
    fn layout_and_budget_checks_reject_overflow_and_invalid_capacities() {
        assert_eq!(align_up(u64::MAX, 8), None);
        assert_eq!(align_up(16, 1), Some(16));
        assert_eq!(align_up(16, 8), Some(16));
        assert_eq!(align_up(17, 8), Some(24));

        // Array multiplication overflow in checked type layout.
        let src = r#"
struct Huge {
    data: [u64; 9223372036854775807],
}
"#;
        let ast = parse_source(src).unwrap();
        let sdecl = ast
            .items
            .iter()
            .find_map(|i| match &i.kind {
                TopItemKind::Struct(s) => Some(s),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            compute_struct_layout_checked(sdecl, &BTreeMap::new(), crate::TargetProfile::LINUX_X64),
            None
        );

        // Dyn and fn pointer widths vary between wasm32 and 64-bit native.
        let ptr_src = r#"
struct Callbacks {
    cb: fn(i64) -> i64,
    pair: (u8, i64),
}
"#;
        let past = parse_source(ptr_src).unwrap();
        let pdecl = past
            .items
            .iter()
            .find_map(|i| match &i.kind {
                TopItemKind::Struct(s) => Some(s),
                _ => None,
            })
            .unwrap();
        let l64 =
            compute_struct_layout_checked(pdecl, &BTreeMap::new(), crate::TargetProfile::LINUX_X64)
                .unwrap();
        let l32 = compute_struct_layout_checked(
            pdecl,
            &BTreeMap::new(),
            crate::TargetProfile::WASM32_UNKNOWN,
        )
        .unwrap();
        assert_eq!(l64.fields[0].2, 8);
        assert_eq!(l32.fields[0].2, 4);

        // Capacity zero, capacity above MAX_TASK_GROUP_CAPACITY, and frame size overflow.
        let huge_frame = AsyncFrameLayout {
            fn_name: "huge".into(),
            state_tag_bytes: 8,
            captured_locals: Vec::new(),
            child_pool_bytes: 0,
            total_size: u64::MAX - 3,
            align: 8,
        };
        assert_eq!(
            compute_task_group_budget(&huge_frame, 1, crate::TargetProfile::LINUX_X64),
            None
        );
        let ok_frame = AsyncFrameLayout {
            fn_name: "ok".into(),
            state_tag_bytes: 8,
            captured_locals: Vec::new(),
            child_pool_bytes: 0,
            total_size: 256,
            align: 8,
        };
        assert_eq!(
            compute_task_group_budget(&ok_frame, 0, crate::TargetProfile::LINUX_X64),
            None
        );
        assert_eq!(
            compute_task_group_budget(
                &ok_frame,
                MAX_TASK_GROUP_CAPACITY + 1,
                crate::TargetProfile::LINUX_X64
            ),
            None
        );
        let half_max_frame = AsyncFrameLayout {
            fn_name: "big".into(),
            state_tag_bytes: 8,
            captured_locals: Vec::new(),
            child_pool_bytes: 0,
            total_size: (i64::MAX as u64) / 2,
            align: 8,
        };
        assert_eq!(
            compute_task_group_budget(&half_max_frame, 4, crate::TargetProfile::LINUX_X64),
            None
        );
    }

    #[test]
    fn external_resource_budgets_compute_256_connection_server_totals() {
        let std_srv = ExternalResourceBudgets::STANDARD_SERVER;
        let tcp_256 = std_srv.total_bytes(256, false, 0).unwrap();
        let tls_256 = std_srv.total_bytes(256, true, 0).unwrap();
        let tls_256_workers = std_srv.total_bytes(256, true, 4).unwrap();
        assert_eq!(tcp_256, 256 * 64 * 1024);
        assert_eq!(tls_256, 256 * (64 + 48) * 1024);
        assert_eq!(tls_256_workers, tls_256 + 4 * 2 * 1024 * 1024);
        assert_eq!(std_srv.total_bytes(u64::MAX, true, 0), None);
    }
}
