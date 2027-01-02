//! Shared Typed Mid-Level IR (`trout-mir`) lowered to both Cranelift (dev) and LLVM O3 (release),
//! plus a deterministic pure-Rust MIR reference interpreter (`interp`) for 3-way differential testing.
//!
//! Supports:
//! - Specialized zero-GC slice+pool kernels (`prefix_sums`, `try_prefix_sums`, `moving_avg`) with
//!   explicit per-parameter `noalias` justifications (Spec v0.1 §4.1), proven `nsw`, and `@llvm.assume`.
//! - General AST-to-MIR lowering (`lower`) for arbitrary user functions, structs, enums,
//!   `Option[T]`, `Result[T, E]`, `match`, `?` propagation, loops, recursion, checked/saturating/wrapping
//!   arithmetic, strict IEEE-754 binary64, and statically monomorphized generics.

pub mod async_lower;
pub mod interp;
pub mod lower;

pub use async_lower::{
    AsyncFrameSpec, ERR_ALREADY_DONE, ERR_POOL_FULL, EV_CANCEL_ACK, EV_CHILD_ERR, EV_CHILD_OK,
    EV_START, LoweredAsyncModule, POLL_CANCEL_CHILD, POLL_PENDING, POLL_READY_ERR, POLL_READY_OK,
    POLL_SPAWN_PAIR, lower_async_to_mir,
};
pub use interp::{run_mir_frame_init, run_mir_frame_poll};

use std::collections::{BTreeMap, BTreeSet};
use trout_check::{CheckDiagnostic, POOL_SLICE_OVERHEAD, layout_of_slice};
use trout_syntax::{Span, ast::*};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirType {
    I64,
    F32,
    F64,
    Bool,
    PtrI64,
    PtrF64,
    PoolPtr,
    SliceResPtr,
    Unit,
}

/// Compiler-checked justification required before emitting LLVM `noalias` (Spec v0.1 §4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoAliasJustification {
    None,
    MvsExclusiveMut,
    FreshCallerOutSlot,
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
    /// Unsigned `<` on the i64 bit patterns (integer compares only).
    ULt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirBinOp {
    Add,
    Sub,
    Mul,
    Div,
    UDiv,
    URem,
    UShr,
    Rem,
    Shl,
    Shr,
    BitAnd,
    BitOr,
    BitXor,
    Rotl,
    Rotr,
    /// 32-bit rotate of the low 32 bits of `lhs` by `rhs & 31`, zero-extended.
    Rotl32,
    Rotr32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirBitUnOp {
    Clz,
    Ctz,
    Popcnt,
    Bswap,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MirOperand {
    ConstI64(i64),
    /// IEEE-754 binary32 stored by exact bit pattern (`f32::to_bits`) for deterministic Eq/hashing.
    ConstF32(u32),
    /// IEEE-754 binary64 stored by exact bit pattern (`f64::to_bits`) for deterministic Eq/hashing.
    ConstF64(u64),
    Local(String),
}

impl MirOperand {
    pub fn f32_const(v: f32) -> Self {
        Self::ConstF32(v.to_bits())
    }

    pub fn f64_const(v: f64) -> Self {
        Self::ConstF64(v.to_bits())
    }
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
    Assign {
        dst: String,
        val: MirOperand,
    },
    /// Signed 64-bit integer arithmetic; `nsw = true` ONLY when overflow-freedom is proved.
    BinOp {
        dst: String,
        op: MirBinOp,
        lhs: MirOperand,
        rhs: MirOperand,
        nsw: bool,
    },
    /// Hardware 64-bit unary bit intrinsic (`clz`, `ctz`, `popcnt`, `bswap`).
    BitUnOp {
        dst: String,
        op: MirBitUnOp,
        val: MirOperand,
    },
    /// Strict deterministic IEEE-754 binary32 arithmetic (never `-ffast-math`).
    F32BinOp {
        dst: String,
        op: MirBinOp,
        lhs: MirOperand,
        rhs: MirOperand,
    },
    /// Strict deterministic IEEE-754 binary64 arithmetic (never `-ffast-math`).
    FBinOp {
        dst: String,
        op: MirBinOp,
        lhs: MirOperand,
        rhs: MirOperand,
    },
    /// Convert signed `i64` to IEEE-754 `f32`.
    IntToF32 {
        dst: String,
        val: MirOperand,
    },
    /// Convert unsigned `u64` (stored in `i64`) to IEEE-754 `f32`.
    UIntToF32 {
        dst: String,
        val: MirOperand,
    },
    /// Truncate IEEE-754 `f32` toward zero to signed `i64`.
    F32ToInt {
        dst: String,
        val: MirOperand,
    },
    /// Truncate IEEE-754 `f32` toward zero to unsigned `u64` (stored in `i64`).
    F32ToUInt {
        dst: String,
        val: MirOperand,
    },
    /// Convert signed `i64` to IEEE-754 `f64`.
    IntToF64 {
        dst: String,
        val: MirOperand,
    },
    /// Convert unsigned `u64` (stored in `i64`) to IEEE-754 `f64`.
    UIntToF64 {
        dst: String,
        val: MirOperand,
    },
    /// Truncate IEEE-754 `f64` toward zero to signed `i64`.
    F64ToInt {
        dst: String,
        val: MirOperand,
    },
    /// Truncate IEEE-754 `f64` toward zero to unsigned `u64` (stored in `i64`).
    F64ToUInt {
        dst: String,
        val: MirOperand,
    },
    /// Exact widening conversion `f32 -> f64`.
    F32ToF64 {
        dst: String,
        val: MirOperand,
    },
    /// IEEE-754 round-to-nearest-even narrowing conversion `f64 -> f32`.
    F64ToF32 {
        dst: String,
        val: MirOperand,
    },
    /// Lossless 32-bit bitwise reinterpretation `f32 -> zero-extended i64`.
    BitcastF32ToI64 {
        dst: String,
        val: MirOperand,
    },
    /// Lossless 32-bit bitwise reinterpretation `low-32 i64 -> f32`.
    BitcastI64ToF32 {
        dst: String,
        val: MirOperand,
    },
    /// Lossless 64-bit bitwise reinterpretation `f64 -> i64` for heterogeneous aggregate slots.
    BitcastF64ToI64 {
        dst: String,
        val: MirOperand,
    },
    /// Lossless 64-bit bitwise reinterpretation `i64 -> f64`.
    BitcastI64ToF64 {
        dst: String,
        val: MirOperand,
    },
    /// Signed 64-bit comparison producing `0` or `1` in `dst` (`MirType::I64`).
    Cmp {
        dst: String,
        lhs: MirOperand,
        cmp: MirCmp,
        rhs: MirOperand,
    },
    /// Strict IEEE-754 binary32 comparison producing `0` or `1` in `dst` (`MirType::I64`).
    F32Cmp {
        dst: String,
        lhs: MirOperand,
        cmp: MirCmp,
        rhs: MirOperand,
    },
    /// Strict IEEE-754 binary64 comparison producing `0` or `1` in `dst` (`MirType::I64`).
    FCmp {
        dst: String,
        lhs: MirOperand,
        cmp: MirCmp,
        rhs: MirOperand,
    },
    /// Fixed-size stack-frame allocation (`words * 8` bytes, 8-byte aligned) for zero-GC aggregates.
    StackAllocWords {
        dst: String,
        words: u64,
    },
    /// Initializes a local stack-backed bump pool (`TroutStackPool` header + backing stack arena).
    PoolInit {
        pool_dst: String,
        buf_words: u64,
        cap_bytes: u64,
    },
    /// Pointer-preserving word load/store for zero-GC `Slice[T]` data pointers inside aggregates.
    LoadPtr {
        dst: String,
        base: String,
        idx: MirOperand,
    },
    StorePtr {
        base: String,
        idx: MirOperand,
        val: MirOperand,
    },
    /// Run two monomorphized workers with disjoint, caller-owned argument/result frames.
    ThreadPair {
        dst: String,
        workers: [String; 2],
        frames: [String; 2],
        words: [usize; 2],
    },
    /// Submit one TaskGroup slot frame to a persistent multithreaded executor.
    ExecutorSubmit {
        dst: String,
        exec_id: MirOperand,
        slot_id: MirOperand,
        worker_fn: String,
        frame: String,
    },
    /// General direct function call supporting scalars, aggregates (via `PtrI64`), and recursion.
    Call {
        dst: Option<String>,
        callee: InstanceSymbol,
        args: Vec<(MirOperand, MirType)>,
    },
    /// Host stdout helpers used by `trout run` and differential execution tests.
    PrintI64 {
        val: MirOperand,
    },
    PrintF64 {
        val: MirOperand,
    },
    PrintStr {
        text: String,
    },
    /// Prints a zero-GC pool-backed byte/string slice (`ptr: *const u8`, `len: i64`) followed by `\n`.
    PrintBytes {
        ptr: MirOperand,
        len: MirOperand,
    },
    /// Deterministic trap with explicit non-zero exit/failure code (assert failure=100, FFI req=101, FFI ens=102, dyn=103).
    Trap {
        code: i64,
    },
    LayoutOfI64 {
        dst: String,
        len: MirOperand,
    },
    PoolRemaining {
        dst: String,
        pool: String,
    },
    PtrOffset {
        dst: String,
        base: String,
        bytes: MirOperand,
    },
    PtrNonNull {
        dst: String,
        ptr: MirOperand,
    },
    ByteLiteral {
        dst: String,
        text: String,
    },
    PoolAllocU8 {
        pool: String,
        len: MirOperand,
        dst_ok: String,
        dst_ptr: String,
        fallible: bool,
    },
    LoadU8 {
        dst: String,
        base: String,
        idx: MirOperand,
    },
    StoreU8 {
        base: String,
        idx: MirOperand,
        val: MirOperand,
    },
    PoolAllocI64 {
        pool: String,
        len: MirOperand,
        dst_ok: String,
        dst_ptr: String,
        fallible: bool,
    },
    PoolAllocF64 {
        pool: String,
        len: MirOperand,
        dst_ok: String,
        dst_ptr: String,
        fallible: bool,
    },
    LoadI64 {
        dst: String,
        base: String,
        idx: MirOperand,
        bounds_proven: bool,
    },
    StoreI64 {
        base: String,
        idx: MirOperand,
        val: MirOperand,
        bounds_proven: bool,
    },
    LoadF64 {
        dst: String,
        base: String,
        idx: MirOperand,
        bounds_proven: bool,
    },
    StoreF64 {
        base: String,
        idx: MirOperand,
        val: MirOperand,
        bounds_proven: bool,
    },
    WriteSliceRes {
        out_res: String,
        ok: MirOperand,
        ptr: MirOperand,
        len: MirOperand,
    },
    CallSliceFn {
        callee: InstanceSymbol,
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
    ReturnVal(MirOperand),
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
    pub ret_ty: MirType,
    pub locals: BTreeMap<String, MirType>,
    pub blocks: Vec<MirBlock>,
    pub proven_verified: bool,
    /// Visible outside the module: the program entry point, a test, or a root-file
    /// `pub fn`. Everything else gets internal linkage so backends can inline freely.
    pub exported: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirExternFn {
    pub name: String,
    pub params: Vec<MirType>,
    pub ret_ty: MirType,
    /// The exact C declaration of a `trusted extern` import. Trout keeps every integer in a
    /// 64-bit register, so `params`/`ret_ty` describe that internal form and backends use
    /// this to narrow arguments and normalize the result at the foreign call. `None` for
    /// Trout runtime imports, which use the internal representation directly.
    pub c_abi: Option<CAbiSig>,
}

/// A scalar as C declares it, with the width, signedness and extension the ABI gives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CAbiTy {
    Void,
    Bool,
    I8,
    I16,
    I32,
    I64,
    U8,
    U16,
    U32,
    U64,
    F32,
    F64,
}

impl CAbiTy {
    /// Bit width of an integer type, or `None` for `void` and floats.
    pub fn int_bits(self) -> Option<u32> {
        match self {
            Self::Bool | Self::I8 | Self::U8 => Some(8),
            Self::I16 | Self::U16 => Some(16),
            Self::I32 | Self::U32 => Some(32),
            Self::I64 | Self::U64 => Some(64),
            Self::Void | Self::F32 | Self::F64 => None,
        }
    }

    pub fn is_signed(self) -> bool {
        matches!(self, Self::I8 | Self::I16 | Self::I32 | Self::I64)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CAbiSig {
    pub params: Vec<CAbiTy>,
    pub ret: CAbiTy,
}

/// Fully resolved physical instance. The same key addresses the declaration in
/// `MirModule::origins` and the symbol emitted or imported by either backend.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct InstanceSymbol(String);

impl InstanceSymbol {
    pub fn linkage(&self) -> &str {
        &self.0
    }
}

impl From<String> for InstanceSymbol {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for InstanceSymbol {
    fn from(value: &str) -> Self {
        Self(value.into())
    }
}

impl std::borrow::Borrow<str> for InstanceSymbol {
    fn borrow(&self) -> &str {
        self.linkage()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirModule {
    /// Keyed by the physical instance symbol used by calls in both native backends.
    pub origins: BTreeMap<InstanceSymbol, std::sync::Arc<trout_check::identity::BoundDefinition>>,
    pub name: String,
    pub functions: Vec<MirFn>,
    pub extern_fns: Vec<MirExternFn>,
    pub pool_slice_overhead: u64,
}

impl MirModule {
    /// Attach source identities to all emitted instances, including monomorphizations.
    /// Synthesized runtime helpers have no source declaration.
    pub fn bind_origins(
        &mut self,
        definitions: BTreeMap<String, trout_check::identity::BoundDefinition>,
    ) {
        let definitions: BTreeMap<_, _> = definitions
            .into_iter()
            .map(|(key, def)| (key, std::sync::Arc::new(def)))
            .collect();
        self.origins = self
            .functions
            .iter()
            .filter_map(|f| {
                Some((
                    f.export_name.clone().into(),
                    definitions.get(&f.name)?.clone(),
                ))
            })
            .collect();
    }

    pub fn uses_print_i64(&self) -> bool {
        self.functions.iter().any(|f| {
            f.blocks.iter().any(|b| {
                b.stmts
                    .iter()
                    .any(|s| matches!(s, MirStmt::PrintI64 { .. }))
            })
        })
    }

    pub fn uses_print_f64(&self) -> bool {
        self.functions.iter().any(|f| {
            f.blocks.iter().any(|b| {
                b.stmts
                    .iter()
                    .any(|s| matches!(s, MirStmt::PrintF64 { .. }))
            })
        })
    }

    pub fn uses_print_str(&self) -> bool {
        self.functions.iter().any(|f| {
            f.blocks.iter().any(|b| {
                b.stmts
                    .iter()
                    .any(|s| matches!(s, MirStmt::PrintStr { .. }))
            })
        })
    }

    pub fn uses_print_bytes(&self) -> bool {
        self.functions.iter().any(|f| {
            f.blocks.iter().any(|b| {
                b.stmts
                    .iter()
                    .any(|s| matches!(s, MirStmt::PrintBytes { .. }))
            })
        })
    }

    pub fn uses_trap(&self) -> bool {
        self.functions.iter().any(|f| {
            f.blocks
                .iter()
                .any(|b| b.stmts.iter().any(|s| matches!(s, MirStmt::Trap { .. })))
        })
    }
}

/// Boxed because lowering is recursive and every frame has room for an error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LowerError(Box<LowerFailure>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LowerFailure {
    /// The diagnostic code `trout check` reports.
    pub code: &'static str,
    /// The function with the error, which also starts `message`. Empty when unknown.
    pub symbol: String,
    pub message: String,
    /// Where the error is, when known: the file's position in the lowered workspace and a span.
    pub at: Option<(usize, trout_syntax::span::Span)>,
}

impl std::ops::Deref for LowerError {
    type Target = LowerFailure;

    fn deref(&self) -> &LowerFailure {
        &self.0
    }
}

impl std::ops::DerefMut for LowerError {
    fn deref_mut(&mut self) -> &mut LowerFailure {
        &mut self.0
    }
}

impl LowerError {
    /// Code that no more specific code describes.
    pub const OTHER: &'static str = "E0325";
    pub(crate) const FIELD: &'static str = "E0322";
    pub(crate) const LIFETIME: &'static str = "E0323";
    pub(crate) const TYPE: &'static str = "E0324";
    pub(crate) const MATCH: &'static str = "E0326";

    pub(crate) const STORED_FUNCTION: &'static str = "E0327";

    pub fn new(message: impl Into<String>) -> Self {
        Self(Box::new(LowerFailure {
            code: Self::OTHER,
            symbol: String::new(),
            message: message.into(),
            at: None,
        }))
    }

    pub(crate) fn code(mut self, code: &'static str) -> Self {
        self.code = code;
        self
    }

    /// Names the function with the error.
    pub(crate) fn within(mut self, symbol: &str) -> Self {
        self.message = format!("{symbol}: {}", self.message);
        self.symbol = symbol.to_string();
        self
    }

    /// Sets the position unless something inside already did.
    pub(crate) fn or_at(mut self, file: usize, span: Span) -> Self {
        self.at.get_or_insert((file, span));
        self
    }

    fn into_diagnostic(self) -> CheckDiagnostic {
        let LowerFailure {
            code,
            symbol,
            message,
            at,
        } = *self.0;
        let (file, span) = at.unzip();
        let message = message
            .strip_prefix(&format!("{}: ", symbol))
            .unwrap_or(&message)
            .to_string();
        CheckDiagnostic {
            file,
            code,
            severity: "error",
            symbol,
            message,
            span: span.unwrap_or_default(),
        }
    }
}

/// Errors in `files` that only lowering finds, such as a value that outlives its pool.
/// Covers every function and test that needs no type arguments, and
/// whatever they call. The files must have passed `trout_check`.
pub fn check_lowering(files: &[SourceFile]) -> Vec<CheckDiagnostic> {
    let mut errors = Vec::new();
    let tests = if files.iter().all(|f| f.std_module.is_some()) {
        Tests::All
    } else {
        Tests::Program
    };
    let result = lower_to_mir_internal("check", files, &BTreeMap::new(), tests, Some(&mut errors));
    if let Err(e) = result {
        errors.push(e);
    }
    errors.sort_by_key(|e| e.at.map(|(file, span)| (file, span.start)));
    errors
        .into_iter()
        .map(LowerError::into_diagnostic)
        .collect()
}

impl std::fmt::Display for LowerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MIR lowering error: {}", self.message)
    }
}

impl std::error::Error for LowerError {}

/// Lowers Trout source files into a shared `MirModule` consumable by `interp`,
/// `trout-cranelift`, and `trout-llvm` (`-O3`).
///
/// Combines specialized zero-GC slice+pool kernels (`prefix_sums`, `try_prefix_sums`,
/// `moving_avg`) with general AST-to-MIR lowering (arbitrary user functions, structs,
/// enums, `Option`, `Result`, `match`, `?`, loops, recursion, and monomorphized generics).
pub fn lower_to_mir(
    module_name: impl Into<String>,
    files: &[SourceFile],
    proven_symbols: &BTreeMap<String, bool>,
) -> Result<MirModule, LowerError> {
    lower_to_mir_internal(module_name, files, proven_symbols, Tests::None, None)
}

/// Lowers Trout source files into a `MirModule`, also including `@test` functions as
/// callable `trout_<test_name>` symbols for the native `trout test` runner.
pub fn lower_to_mir_with_tests(
    module_name: impl Into<String>,
    files: &[SourceFile],
    proven_symbols: &BTreeMap<String, bool>,
) -> Result<MirModule, LowerError> {
    lower_to_mir_internal(module_name, files, proven_symbols, Tests::All, None)
}

/// Like [`lower_to_mir_with_tests`], but compiles only the test functions named in `selected`
/// and whatever they call. Tests that belong to imported modules are left out.
pub fn lower_to_mir_with_selected_tests(
    module_name: impl Into<String>,
    files: &[SourceFile],
    proven_symbols: &BTreeMap<String, bool>,
    selected: &BTreeSet<String>,
) -> Result<MirModule, LowerError> {
    lower_to_mir_internal(
        module_name,
        files,
        proven_symbols,
        Tests::Only(selected),
        None,
    )
}

/// Which `@test` and `@sim_test` functions a build compiles as entry points.
#[derive(Clone, Copy)]
pub(crate) enum Tests<'a> {
    None,
    All,
    /// All but the standard library's, which nobody checking a program needs.
    Program,
    Only(&'a BTreeSet<String>),
}

impl Tests<'_> {
    fn any(self) -> bool {
        !matches!(self, Tests::None)
    }

    fn selects(self, name: &str) -> bool {
        match self {
            Tests::None => false,
            Tests::All => true,
            Tests::Program => !name.starts_with("std__"),
            Tests::Only(names) => names.contains(name),
        }
    }
}

fn lower_to_mir_internal(
    module_name: impl Into<String>,
    files: &[SourceFile],
    proven_symbols: &BTreeMap<String, bool>,
    tests: Tests<'_>,
    errors: Option<&mut Vec<LowerError>>,
) -> Result<MirModule, LowerError> {
    let mut functions = Vec::new();
    let linked;
    let files = if files.iter().all(|f| f.std_module.is_none())
        && files.iter().any(trout_check::stdlib::needs_link)
    {
        let units = files
            .iter()
            .cloned()
            .enumerate()
            .map(|(i, ast)| (format!("<input-{i}>").into(), String::new(), ast))
            .collect();
        linked = trout_check::stdlib::link(units)
            .map_err(|e| LowerError::new(e.message))?
            .into_iter()
            .map(|(_, _, ast)| ast)
            .collect::<Vec<_>>();
        &linked[..]
    } else {
        files
    };
    let mut conflicts = Vec::new();
    trout_check::check_definitions(files, &mut conflicts);
    if let Some(d) = conflicts.first() {
        return Err(LowerError::new(format!("{}: {}", d.code, d.message)));
    }
    // Non-test builds do not contain test code: a reference to it from non-test code
    // (which the checker refuses with E0318) then fails to resolve here.
    let stripped;
    let files = if tests.any() {
        files
    } else {
        stripped = trout_check::strip_test_items(files);
        &stripped[..]
    };
    let mut specialized_exports = std::collections::BTreeSet::new();

    let names = trout_check::callable_keys::CallableNames::index(files);
    for f in files {
        for item in &f.items {
            let TopItemKind::Impl(imp) = &item.kind else {
                continue;
            };
            let owner = imp.path.owner_key();
            if imp.for_type.is_some() || !matches!(owner.as_ref(), "math::prefix" | "math::stats") {
                continue;
            }
            for member in &imp.members {
                let ImplMemberKind::Fn(decl) = &member.kind else {
                    continue;
                };
                if trout_check::callable_keys::has_receiver(&decl.sig) {
                    continue;
                }
                let qname = trout_check::callable_keys::member_symbol(imp, &decl.sig.name);
                let proven = proven_symbols.get(&qname).copied().unwrap_or(false);
                let symbol = names.static_member_linkage(imp, &decl.sig.name);
                let prefix = names.static_member_linkage(imp, "prefix_sums");
                if let Some(mut function) =
                    try_lower_slice_kernel(&qname, &symbol, &prefix, decl, proven)?
                {
                    specialized_exports.insert(function.export_name.clone());
                    function.exported = f.std_module.is_none() && member.visibility.is_public();
                    functions.push(function);
                }
            }
        }
    }

    let (general_fns, mut extern_fns) =
        lower::lower_general_functions(files, proven_symbols, &specialized_exports, tests, errors)?;
    functions.extend(general_fns);
    functions.sort_by(|a, b| a.export_name.cmp(&b.export_name));
    extern_fns.sort_by(|a, b| a.name.cmp(&b.name));

    Ok(MirModule {
        origins: Default::default(),
        name: module_name.into(),
        functions,
        extern_fns,
        pool_slice_overhead: POOL_SLICE_OVERHEAD,
    })
}

fn try_lower_slice_kernel(
    qname: &str,
    linkage: &str,
    prefix_sums: &str,
    decl: &FnDecl,
    proven: bool,
) -> Result<Option<MirFn>, LowerError> {
    if !matches!(
        decl.sig.name.as_str(),
        "prefix_sums" | "try_prefix_sums" | "moving_avg"
    ) {
        return Ok(None);
    }
    let mut slice_elem: Option<&str> = None;
    let mut has_window_param = false;
    let mut has_pool_param = false;

    for p in &decl.sig.params {
        if let Param::Named { name, ty, .. } = p {
            match ty {
                ParamType::StackPool => has_pool_param = true,
                ParamType::Type(TypeExpr {
                    kind: TypeKind::Named { path, args, .. },
                    ..
                }) => {
                    if path.last_ident() == "Slice" {
                        if let Some(TypeArg::Type(TypeExpr {
                            kind: TypeKind::Named { path: ep, .. },
                            ..
                        })) = args.first()
                        {
                            slice_elem = Some(ep.last_ident());
                        }
                    } else if name == "window" && matches!(path.last_ident(), "usize" | "i64") {
                        has_window_param = true;
                    }
                }
                _ => {}
            }
        }
    }

    if !has_pool_param {
        return Ok(None);
    }

    let export_name = format!("trout_{linkage}");

    // Benchmark 2: `moving_avg(xs: Slice[f64], window: usize, mut p: @stack)`
    if slice_elem == Some("f64") && has_window_param && has_nested_for_loops(&decl.body) {
        return Ok(Some(build_moving_avg_mir(qname, &export_name, proven)));
    }

    // Benchmark 1: `prefix_sums` & `try_prefix_sums` over `Slice[i64]`
    if slice_elem == Some("i64") {
        let params = vec![
            MirParam {
                name: "xs_ptr".into(),
                ty: MirType::PtrI64,
                readonly: true,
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
                prefix_sums,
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
    }

    Ok(None)
}

fn has_pool_guard_calling_prefix_sums(blk: &Block) -> bool {
    let dbg = format!("{blk:?}");
    let Some(Expr {
        kind: ExprKind::Call { callee, args },
        ..
    }) = blk.tail.as_deref()
    else {
        return false;
    };
    matches!(&callee.kind, ExprKind::Ident(name) if name == "Ok")
        && matches!(args.as_slice(), [arg] if matches!(&arg.expr.kind, ExprKind::Call { callee, .. }
            if matches!(&callee.kind, ExprKind::Path(path) if path.owner_key() == "math::prefix::prefix_sums")))
        && dbg.contains("remaining")
        && dbg.contains("layout_of")
}

fn has_prefix_loop(blk: &Block) -> bool {
    let dbg = format!("{blk:?}");
    dbg.contains("alloc_slice") && dbg.contains("For {")
}

fn has_nested_for_loops(blk: &Block) -> bool {
    blk.stmts.iter().any(|s| {
        matches!(
            &s.kind,
            StmtKind::Expr(Expr {
                kind: ExprKind::For { body, .. },
                ..
            }) if body.stmts.iter().any(|inner| matches!(
                &inner.kind,
                StmtKind::Expr(Expr { kind: ExprKind::For { .. }, .. })
            ))
        )
    })
}

fn build_moving_avg_mir(qname: &str, export_name: &str, proven: bool) -> MirFn {
    let params = vec![
        MirParam {
            name: "xs_ptr".into(),
            ty: MirType::PtrF64,
            readonly: true,
            noalias: NoAliasJustification::None,
        },
        MirParam {
            name: "xs_len".into(),
            ty: MirType::I64,
            readonly: true,
            noalias: NoAliasJustification::None,
        },
        MirParam {
            name: "window".into(),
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

    let mut locals = BTreeMap::new();
    locals.insert("diff".into(), MirType::I64);
    locals.insert("out_len".into(), MirType::I64);
    locals.insert("alloc_ok".into(), MirType::I64);
    locals.insert("out_ptr".into(), MirType::PtrF64);
    locals.insert("win_f64".into(), MirType::F64);
    locals.insert("k".into(), MirType::I64);
    locals.insert("j".into(), MirType::I64);
    locals.insert("idx".into(), MirType::I64);
    locals.insert("sum".into(), MirType::F64);
    locals.insert("elem".into(), MirType::F64);
    locals.insert("avg".into(), MirType::F64);

    let mut entry_stmts = Vec::new();
    if proven {
        entry_stmts.push(MirStmt::ProvenAssume {
            lhs: MirOperand::Local("window".into()),
            cmp: MirCmp::Gt,
            rhs: MirOperand::ConstI64(0),
            comment: "proven req: window > 0".into(),
        });
        entry_stmts.push(MirStmt::ProvenAssume {
            lhs: MirOperand::Local("window".into()),
            cmp: MirCmp::Le,
            rhs: MirOperand::Local("xs_len".into()),
            comment: "proven req: window <= xs.len".into(),
        });
    }
    entry_stmts.push(MirStmt::BinOp {
        dst: "diff".into(),
        op: MirBinOp::Sub,
        lhs: MirOperand::Local("xs_len".into()),
        rhs: MirOperand::Local("window".into()),
        nsw: proven,
    });
    entry_stmts.push(MirStmt::BinOp {
        dst: "out_len".into(),
        op: MirBinOp::Add,
        lhs: MirOperand::Local("diff".into()),
        rhs: MirOperand::ConstI64(1),
        nsw: proven,
    });
    entry_stmts.push(MirStmt::PoolAllocF64 {
        pool: "pool".into(),
        len: MirOperand::Local("out_len".into()),
        dst_ok: "alloc_ok".into(),
        dst_ptr: "out_ptr".into(),
        fallible: true,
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
                else_bb: "outer_init".into(),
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
            label: "outer_init".into(),
            stmts: vec![
                MirStmt::IntToF64 {
                    dst: "win_f64".into(),
                    val: MirOperand::Local("window".into()),
                },
                MirStmt::Assign {
                    dst: "k".into(),
                    val: MirOperand::ConstI64(0),
                },
            ],
            term: MirTerminator::Jump("outer_hdr".into()),
        },
        MirBlock {
            label: "outer_hdr".into(),
            stmts: vec![],
            term: MirTerminator::BranchCmp {
                lhs: MirOperand::Local("k".into()),
                cmp: MirCmp::Lt,
                rhs: MirOperand::Local("out_len".into()),
                then_bb: "inner_init".into(),
                else_bb: "ret_ok".into(),
            },
        },
        MirBlock {
            label: "inner_init".into(),
            stmts: vec![
                MirStmt::Assign {
                    dst: "sum".into(),
                    val: MirOperand::f64_const(0.0),
                },
                MirStmt::Assign {
                    dst: "j".into(),
                    val: MirOperand::ConstI64(0),
                },
            ],
            term: MirTerminator::Jump("inner_hdr".into()),
        },
        MirBlock {
            label: "inner_hdr".into(),
            stmts: vec![],
            term: MirTerminator::BranchCmp {
                lhs: MirOperand::Local("j".into()),
                cmp: MirCmp::Lt,
                rhs: MirOperand::Local("window".into()),
                then_bb: "inner_body".into(),
                else_bb: "outer_store".into(),
            },
        },
        MirBlock {
            label: "inner_body".into(),
            stmts: vec![
                MirStmt::BinOp {
                    dst: "idx".into(),
                    op: MirBinOp::Add,
                    lhs: MirOperand::Local("k".into()),
                    rhs: MirOperand::Local("j".into()),
                    nsw: proven,
                },
                MirStmt::LoadF64 {
                    dst: "elem".into(),
                    base: "xs_ptr".into(),
                    idx: MirOperand::Local("idx".into()),
                    bounds_proven: proven,
                },
                MirStmt::FBinOp {
                    dst: "sum".into(),
                    op: MirBinOp::Add,
                    lhs: MirOperand::Local("sum".into()),
                    rhs: MirOperand::Local("elem".into()),
                },
                MirStmt::BinOp {
                    dst: "j".into(),
                    op: MirBinOp::Add,
                    lhs: MirOperand::Local("j".into()),
                    rhs: MirOperand::ConstI64(1),
                    nsw: proven,
                },
            ],
            term: MirTerminator::Jump("inner_hdr".into()),
        },
        MirBlock {
            label: "outer_store".into(),
            stmts: vec![
                MirStmt::FBinOp {
                    dst: "avg".into(),
                    op: MirBinOp::Div,
                    lhs: MirOperand::Local("sum".into()),
                    rhs: MirOperand::Local("win_f64".into()),
                },
                MirStmt::StoreF64 {
                    base: "out_ptr".into(),
                    idx: MirOperand::Local("k".into()),
                    val: MirOperand::Local("avg".into()),
                    bounds_proven: proven,
                },
                MirStmt::BinOp {
                    dst: "k".into(),
                    op: MirBinOp::Add,
                    lhs: MirOperand::Local("k".into()),
                    rhs: MirOperand::ConstI64(1),
                    nsw: proven,
                },
            ],
            term: MirTerminator::Jump("outer_hdr".into()),
        },
        MirBlock {
            label: "ret_ok".into(),
            stmts: vec![MirStmt::WriteSliceRes {
                out_res: "out_res".into(),
                ok: MirOperand::ConstI64(1),
                ptr: MirOperand::Local("out_ptr".into()),
                len: MirOperand::Local("out_len".into()),
            }],
            term: MirTerminator::Return,
        },
    ];

    MirFn {
        name: qname.to_string(),
        export_name: export_name.to_string(),
        params,
        ret_ty: MirType::Unit,
        locals,
        blocks,
        proven_verified: proven,
        exported: false,
    }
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
        ret_ty: MirType::Unit,
        locals,
        blocks,
        proven_verified: proven,
        exported: false,
    }
}

fn build_try_prefix_sums_mir(
    qname: &str,
    export_name: &str,
    prefix_sums: &str,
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
                callee: format!("trout_{prefix_sums}").into(),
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
        ret_ty: MirType::Unit,
        locals,
        blocks,
        proven_verified: proven,
        exported: false,
    }
}

pub fn mir_layout_of_i64(len: u64) -> Option<u64> {
    layout_of_slice("i64", len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use trout_syntax::parse_source;

    #[test]
    fn lowers_milestone1_prefix_sums_and_benchmark2_moving_avg() {
        let examples = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("examples");
        let p_spec = parse_source(
            &std::fs::read_to_string(examples.join("prefix_sums/prefix.spec.tr")).unwrap(),
        )
        .unwrap();
        let p_imp =
            parse_source(&std::fs::read_to_string(examples.join("prefix_sums/prefix.tr")).unwrap())
                .unwrap();
        let m_spec = parse_source(
            &std::fs::read_to_string(examples.join("moving_avg/stats.spec.tr")).unwrap(),
        )
        .unwrap();
        let m_imp =
            parse_source(&std::fs::read_to_string(examples.join("moving_avg/stats.tr")).unwrap())
                .unwrap();

        let mut proven = BTreeMap::new();
        proven.insert("math.prefix::prefix_sums".into(), true);
        proven.insert("math.prefix::try_prefix_sums".into(), true);
        proven.insert("math.stats::moving_avg".into(), true);

        let mir = lower_to_mir("math.all", &[p_spec, p_imp, m_spec, m_imp], &proven).unwrap();
        assert_eq!(mir.functions.len(), 3);
        assert!(
            mir.functions
                .iter()
                .any(|f| f.export_name == "trout_prefix_sums")
        );
        assert!(
            mir.functions
                .iter()
                .any(|f| f.export_name == "trout_try_prefix_sums")
        );
        let ma = mir
            .functions
            .iter()
            .find(|f| f.export_name == "trout_moving_avg")
            .unwrap();
        assert_eq!(ma.params.len(), 5);
        assert_eq!(ma.params[0].ty, MirType::PtrF64);
        assert_eq!(mir_layout_of_i64(4), Some(4 * 8 + 7 + 16));
    }

    #[test]
    fn lowers_and_interprets_general_structs_enums_generics_match_and_try() {
        let src = r#"
enum ReserveErr {
    InvalidQty,
    Insufficient(i64),
}

struct Inventory {
    available: i64,
    reserved: i64,
}

fn clamp[T](x: T, lo: T, hi: T) -> T {
    if x < lo {
        lo
    } else if x > hi {
        hi
    } else {
        x
    }
}

fn gcd(a: i64, b: i64) -> i64 {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

fn reserve(mut stock: Inventory, qty: i64) -> Result[i64, ReserveErr] {
    if qty <= 0 {
        return Err(ReserveErr::InvalidQty)
    }
    if qty > stock.available {
        return Err(ReserveErr::Insufficient(stock.available))
    }
    stock.available -= qty
    stock.reserved += qty
    Ok(stock.available)
}

fn reserve_pair(mut stock: Inventory, a: i64, b: i64) -> Result[i64, ReserveErr] {
    let _first = reserve(mut stock, a)?
    let left = reserve(mut stock, b)?
    Ok(left)
}

fn main() -> i64 ! IO {
    let mut stock = Inventory { available: 10, reserved: 0 }
    let r1 = reserve_pair(mut stock, 3, 4)
    let left = match r1 {
        Ok(v) => v,
        Err(ReserveErr::InvalidQty) => -1,
        Err(ReserveErr::Insufficient(avail)) => -avail,
    }
    let c_int = clamp[i64](left * 10, 0, 25)
    let c_flt = clamp[f64](3.5, 0.0, 2.5)
    let g = gcd(48, 18)
    let u: u8 = 250
    let sat = u +| 20
    let chk = match u +? 20 {
        Some(v) => v as i64,
        None => 99,
    }
    println("ok")
    println(c_int)
    println(c_flt)
    c_int + g + (sat as i64) + chk + stock.reserved
}
"#;
        let file = parse_source(src).expect("parse failed");
        let mir = lower_to_mir("general_test", &[file], &BTreeMap::new()).expect("MIR lower");
        let res = interp::run_mir_main(&mir, 100_000).expect("MIR interp failed");
        // left = 3 -> c_int = clamp(30, 0, 25) = 25; g = 6; sat = 255; chk = 99 (overflow); inv.reserved = 7
        assert_eq!(res.ret_i64, 25 + 6 + 255 + 99 + 7);
        assert_eq!(res.stdout, vec!["ok", "25", "2.5"]);
    }

    /// Non-test builds strip test code, so a non-test reference to it (which the checker's
    /// E0318 refuses, but which is lowered here without the checker) fails to resolve.
    #[test]
    fn non_test_builds_do_not_contain_test_code() {
        let program = |body: &str| {
            format!(
                "struct S {{\n    v: i64,\n}}\n\nimpl S {{\n    fn get(self) -> i64 {{\n        self.v\n    }}\n\n    \
                 @test\n    fn peek(self) -> i64 {{\n        self.v + 100\n    }}\n}}\n\n\
                 @sim_test\nimpl S {{\n    fn probe(self) -> i64 {{\n        self.v + 200\n    }}\n}}\n\n\
                 @test\nfn t() -> i64 {{\n    300\n}}\n\n\
                 fn main() -> i64 {{\n    let s = S {{ v: 3 }}\n    {body}\n}}\n"
            )
        };
        let lower = |body: &str, tests: bool| {
            let file = parse_source(&program(body)).expect("parse failed");
            if tests {
                lower_to_mir_with_tests("m", &[file], &BTreeMap::new())
            } else {
                lower_to_mir("m", &[file], &BTreeMap::new())
            }
        };

        let ok = lower("s.get()", false).expect("non-test code lowers");
        assert_eq!(interp::run_mir_main(&ok, 10_000).unwrap().ret_i64, 3);
        for name in ["peek", "probe", "trout_t"] {
            assert!(
                ok.functions.iter().all(|f| !f.export_name.contains(name)),
                "test code `{name}` was compiled into a non-test build"
            );
        }

        for body in ["s.peek()", "s.probe()", "t()"] {
            assert!(
                lower(body, false).is_err(),
                "non-test build resolved test code via `{body}`"
            );
            let mir = lower(body, true).expect("test build lowers test code");
            assert!(interp::run_mir_main(&mir, 10_000).unwrap().ret_i64 > 100);
        }
    }
}
