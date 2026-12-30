//! `trout describe types [id]` — built-in types, compiler-derived layouts, numeric bounds,
//! region rules, and verification-only values.
//!
//! Fixed sizes and alignments are derived directly from
//! [`trout_check::layout::primitive_layout_for_target`] across [`trout_check::TargetProfile::ALL`],
//! and cross-checked with [`trout_syntax::is_primitive_type`] and
//! [`trout_check::callable_keys::is_builtin_receiver_type`].
//!
//! # `isize` audit outcome (#273)
//! - `docs/spec-v0.3.md §4` names `isize` alongside fixed-width integers.
//! - `trout_syntax::is_primitive_type("isize")` is `false` and
//!   `trout_check::layout::primitive_layout("isize")` returns `None`.
//! - `trout_check::callable_keys::is_builtin_receiver_type("isize")` is `true`, and
//!   checker/MIR/verifier/LIR recognize `"isize"` internally as 64-bit signed.
//! - This catalog records `isize` as `status = "restricted"` with `layout.kind = "unknown"`
//!   (`size_bytes = null`, `align_bytes = null`) without inventing a primitive layout or
//!   changing accepted programs.

use std::collections::BTreeMap;
use trout_check::callable_keys::is_builtin_receiver_type;
use trout_check::layout::{POOL_SLICE_OVERHEAD, primitive_layout_for_target};
use trout_check::{TargetProfile, TypeLayout};
use trout_core::JsonVal;
use trout_syntax::is_primitive_type;

use crate::describe_cmd::{
    AliasMatch, ItemLookup, TopicContent, TopicHandler, TopicSummary, resolve_with_aliases,
};

pub(crate) const TOPIC_HANDLER: TopicHandler = TopicHandler {
    meta: TopicSummary {
        id: "types",
        title: "Built-in Types, Layouts, Ranges, and Verification-Only Values",
        summary: "Primitive scalars, verification-only int/real, region-tagged views, Option/Result, pools, and concurrency types.",
        aliases: &["type", "layouts", "primitives"],
    },
    list: list_types,
    lookup: lookup_type,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NumericRange {
    pub(crate) min: &'static str,
    pub(crate) max: &'static str,
    pub(crate) representation: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LayoutSpec {
    /// Fixed layout derived directly from `trout_check::layout::primitive_layout_for_target`.
    CompilerFixed,
    /// Layout depends on generic type arguments or per-function captures.
    ParameterDependent { note: &'static str },
    /// Specification/ghost-only or abstract type with no fixed runtime storage representation.
    Abstract { note: &'static str },
    /// No compiler primitive layout is defined (kept distinct from zero-sized `unit`).
    Unknown { note: &'static str },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TypeDescriptor {
    pub(crate) id: &'static str,
    pub(crate) aliases: &'static [&'static str],
    pub(crate) category: &'static str,
    pub(crate) status: &'static str,
    pub(crate) availability: &'static str,
    pub(crate) generic_params: &'static [&'static str],
    pub(crate) region_rule: &'static str,
    pub(crate) layout: LayoutSpec,
    pub(crate) numeric_range: Option<NumericRange>,
    pub(crate) summary: &'static str,
    pub(crate) notes: &'static [&'static str],
}

pub(crate) const TYPES: &[TypeDescriptor] = &[
    TypeDescriptor {
        id: "ArenaPool",
        aliases: &["arena-pool"],
        category: "pool",
        status: "supported",
        availability: "runtime_and_contract",
        generic_params: &[],
        region_rule: "owns_region",
        layout: LayoutSpec::CompilerFixed,
        numeric_range: None,
        summary: "Monotonic indexable typed pool (`ArenaPool::fixed(cap)` / `try_reserve`).",
        notes: &[
            "Fixed 32-byte pool handle across all targets; OS reservation requires `! Mem`.",
            "Path-dependent index handles (`p.Idx`, 4 bytes) cannot be mixed across pool instances.",
        ],
    },
    TypeDescriptor {
        id: "Bytes",
        aliases: &["bytes"],
        category: "view",
        status: "supported",
        availability: "runtime_and_contract",
        generic_params: &[],
        region_rule: "region_tagged_@p",
        layout: LayoutSpec::CompilerFixed,
        numeric_range: None,
        summary: "Immutable octet slice view (`Bytes @p`) storing data pointer + 64-bit byte length.",
        notes: &[
            "Fixed 16-byte Trout view layout (align 8) across all profiles, including Wasm32.",
            "Allocating `n` bytes in a `@stack` pool costs `n + 16` bytes (`POOL_SLICE_OVERHEAD = 16`).",
            "Embedded NUL bytes are ordinary data.",
        ],
    },
    TypeDescriptor {
        id: "DetachedHandle",
        aliases: &["detached-handle"],
        category: "pool",
        status: "supported",
        availability: "runtime_and_contract",
        generic_params: &[],
        region_rule: "detached_pool_id",
        layout: LayoutSpec::CompilerFixed,
        numeric_range: None,
        summary: "Generational detached handle (`u64 pool_id + u32 idx + u32 gen`) preventing ABA stale-handle reuse.",
        notes: &[
            "Fixed 16-byte handle (align 8) validated dynamically against its owning `SlotPool`.",
        ],
    },
    TypeDescriptor {
        id: "DetachedIdx",
        aliases: &["detached-idx"],
        category: "pool",
        status: "supported",
        availability: "runtime_and_contract",
        generic_params: &[],
        region_rule: "detached_pool_id",
        layout: LayoutSpec::CompilerFixed,
        numeric_range: None,
        summary: "Detached index handle (`u64 pool_id + u32 idx + pad`) referencing an `ArenaPool` element.",
        notes: &["Fixed 16-byte handle (align 8)."],
    },
    TypeDescriptor {
        id: "DetachedSpan",
        aliases: &["detached-span"],
        category: "pool",
        status: "supported",
        availability: "runtime_and_contract",
        generic_params: &[],
        region_rule: "detached_pool_id",
        layout: LayoutSpec::CompilerFixed,
        numeric_range: None,
        summary: "Detached slice span handle (`u64 pool_id + u32 off + u32 len`) referencing a `SlicePool`.",
        notes: &["Fixed 16-byte handle (align 8)."],
    },
    TypeDescriptor {
        id: "FutureFrame",
        aliases: &["future-frame"],
        category: "concurrency",
        status: "supported",
        availability: "runtime_only",
        generic_params: &[],
        region_rule: "task_pool_scoped",
        layout: LayoutSpec::ParameterDependent {
            note: "Size and alignment depend on each `! Async` function's state tag and locals live across `.await`; inspect concrete sizes with `trout query layout --json`.",
        },
        numeric_range: None,
        summary: "Compiler-generated fixed-size stackless state machine frame for `! Async` functions.",
        notes: &[
            "Allocated deterministically inside an explicit `TaskPool` without hidden heap allocation.",
        ],
    },
    TypeDescriptor {
        id: "MutSlice",
        aliases: &["mut-slice"],
        category: "view",
        status: "supported",
        availability: "runtime_and_contract",
        generic_params: &["T"],
        region_rule: "region_tagged_@p",
        layout: LayoutSpec::CompilerFixed,
        numeric_range: None,
        summary: "Exclusively mutable pool-backed slice (`MutSlice[T] @p`) supporting `.freeze()` to `Slice[T] @p`.",
        notes: &[
            "Fixed 16-byte fat view (align 8) regardless of element type `T`.",
            "Backing `@stack` storage requires `layout_of[T](n) = align_up(size_of[T] * n, align_of[T]) + (align_of[T] - 1) + 16`.",
        ],
    },
    TypeDescriptor {
        id: "Option",
        aliases: &["option"],
        category: "sum_wrapper",
        status: "supported",
        availability: "runtime_and_contract",
        generic_params: &["T"],
        region_rule: "inherits_from_T",
        layout: LayoutSpec::ParameterDependent {
            note: "Generic sum type (`Some(T)` | `None`); concrete layout depends on `T` (conservative compiler estimate: 24 bytes, align 8).",
        },
        numeric_range: None,
        summary: "Optional value enum with variants `Some(T)` and `None`, supporting `?` propagation.",
        notes: &[
            "Returned by checked arithmetic operators (`+?`, `-?`, `*?`) and fallible lookups.",
        ],
    },
    TypeDescriptor {
        id: "PoolFull",
        aliases: &["pool-full"],
        category: "pool",
        status: "supported",
        availability: "runtime_and_contract",
        generic_params: &[],
        region_rule: "none",
        layout: LayoutSpec::Abstract {
            note: "Built-in error unit type returned by fallible pool allocations (`Result[T, PoolFull]`).",
        },
        numeric_range: None,
        summary: "Error type signaling insufficient remaining capacity in an explicit memory pool.",
        notes: &[
            "Fallible pool APIs (`try_alloc_slice`, `try_split`) return `Err(PoolFull)` without moving the pool cursor.",
        ],
    },
    TypeDescriptor {
        id: "Result",
        aliases: &["result"],
        category: "sum_wrapper",
        status: "supported",
        availability: "runtime_and_contract",
        generic_params: &["T", "E"],
        region_rule: "inherits_from_T_E",
        layout: LayoutSpec::ParameterDependent {
            note: "Generic sum type (`Ok(T)` | `Err(E)`); concrete layout depends on `T` and `E` (conservative compiler estimate: 24 bytes, align 8).",
        },
        numeric_range: None,
        summary: "Fallible outcome enum with variants `Ok(T)` and `Err(E)`, supporting `?` propagation.",
        notes: &["Idiomatic error channel for pools, UTF-8 validation, I/O, and networking."],
    },
    TypeDescriptor {
        id: "Slice",
        aliases: &["slice"],
        category: "view",
        status: "supported",
        availability: "runtime_and_contract",
        generic_params: &["T"],
        region_rule: "region_tagged_@p",
        layout: LayoutSpec::CompilerFixed,
        numeric_range: None,
        summary: "Immutable pool-backed element slice view (`Slice[T] @p`) with `.len` and bounds-checked indexing.",
        notes: &[
            "Fixed 16-byte fat view (align 8) across all profiles.",
            "Every indexed access requires `0 <= i && i < xs.len` (proved statically or checked at runtime).",
        ],
    },
    TypeDescriptor {
        id: "SlicePool",
        aliases: &["slice-pool"],
        category: "pool",
        status: "supported",
        availability: "runtime_and_contract",
        generic_params: &[],
        region_rule: "owns_region",
        layout: LayoutSpec::CompilerFixed,
        numeric_range: None,
        summary: "Transactional slice pool (`SlicePool::fixed(cap)`) supporting `mark`, `try_push`, and `rollback_to`.",
        notes: &["Fixed 32-byte pool handle (align 8)."],
    },
    TypeDescriptor {
        id: "SlotPool",
        aliases: &["slot-pool"],
        category: "pool",
        status: "supported",
        availability: "runtime_and_contract",
        generic_params: &[],
        region_rule: "owns_region",
        layout: LayoutSpec::CompilerFixed,
        numeric_range: None,
        summary: "Generational slot pool (`SlotPool::fixed(cap)`) preventing stale-handle ABA reuse (`E0215`).",
        notes: &["Fixed 32-byte pool handle (align 8)."],
    },
    TypeDescriptor {
        id: "StackPool",
        aliases: &["@stack", "stack-pool"],
        category: "pool",
        status: "supported",
        availability: "runtime_and_contract",
        generic_params: &[],
        region_rule: "owns_region",
        layout: LayoutSpec::CompilerFixed,
        numeric_range: None,
        summary: "Lexically scoped O(1)-rollback bump pool (`StackPool::fixed(N)`, `StackPool::virtual(N)`, `@stack`).",
        notes: &[
            "Fixed 32-byte handle (align 8); every slice/Str/Bytes allocation reserves a 16-byte header (`POOL_SLICE_OVERHEAD = 16`).",
            "Sibling tasks in `async scope` require `try_split` for disjoint subpools (`E0305`).",
        ],
    },
    TypeDescriptor {
        id: "Str",
        aliases: &["str"],
        category: "view",
        status: "supported",
        availability: "runtime_and_contract",
        generic_params: &[],
        region_rule: "region_tagged_@p_or_static",
        layout: LayoutSpec::CompilerFixed,
        numeric_range: None,
        summary: "Immutable well-formed UTF-8 string view (`Str @p`) storing data pointer + 64-bit byte count.",
        notes: &[
            "Fixed 16-byte Trout view layout (align 8) across all profiles, including Wasm32.",
            "String literals have static storage duration; pool-allocated strings cost `len + 16` bytes in `@stack` pools.",
        ],
    },
    TypeDescriptor {
        id: "TaskGroup",
        aliases: &["task-group"],
        category: "concurrency",
        status: "supported",
        availability: "runtime_only",
        generic_params: &["In", "Out", "E"],
        region_rule: "region_tagged_@p",
        layout: LayoutSpec::ParameterDependent {
            note: "Bounded structured dynamic task group (`std::task::TaskGroup[In, Out, E] @p`) created inside `async scope`.",
        },
        numeric_range: None,
        summary: "Bounded dynamic structured concurrency group admitting tasks via linear slot permits.",
        notes: &["Defined in `std/task.tr` and scoped to an enclosing `async scope(mut tasks)`."],
    },
    TypeDescriptor {
        id: "TaskPool",
        aliases: &["task-pool"],
        category: "concurrency",
        status: "supported",
        availability: "runtime_only",
        generic_params: &[],
        region_rule: "owns_region",
        layout: LayoutSpec::CompilerFixed,
        numeric_range: None,
        summary: "Fixed-capacity task pool (`TaskPool::fixed(N)`) hosting stackless async frames in `async scope`.",
        notes: &["Fixed 32-byte pool handle (align 8)."],
    },
    TypeDescriptor {
        id: "bool",
        aliases: &["boolean"],
        category: "primitive_scalar",
        status: "supported",
        availability: "runtime_and_contract",
        generic_params: &[],
        region_rule: "none",
        layout: LayoutSpec::CompilerFixed,
        numeric_range: Some(NumericRange {
            min: "false",
            max: "true",
            representation: "boolean",
        }),
        summary: "Boolean truth value (`true` or `false`).",
        notes: &["Fixed 1-byte layout (align 1)."],
    },
    TypeDescriptor {
        id: "char",
        aliases: &["unicode-scalar"],
        category: "primitive_scalar",
        status: "supported",
        availability: "runtime_and_contract",
        generic_params: &[],
        region_rule: "none",
        layout: LayoutSpec::CompilerFixed,
        numeric_range: Some(NumericRange {
            min: "0",
            max: "1114111",
            representation: "unicode_scalar_value",
        }),
        summary: "32-bit Unicode scalar value (U+0000..=U+10FFFF excluding UTF-16 surrogates).",
        notes: &["Fixed 4-byte layout (align 4)."],
    },
    TypeDescriptor {
        id: "f32",
        aliases: &["float32"],
        category: "primitive_scalar",
        status: "supported",
        availability: "runtime_and_contract",
        generic_params: &[],
        region_rule: "none",
        layout: LayoutSpec::CompilerFixed,
        numeric_range: Some(NumericRange {
            min: "-3.40282347e+38",
            max: "3.40282347e+38",
            representation: "ieee754_binary32",
        }),
        summary: "Strict IEEE-754 binary32 floating-point scalar (Spec v0.3 §7).",
        notes: &["Fixed 4-byte layout (align 4); single-word slot in MIR aggregates."],
    },
    TypeDescriptor {
        id: "f64",
        aliases: &["float64"],
        category: "primitive_scalar",
        status: "supported",
        availability: "runtime_and_contract",
        generic_params: &[],
        region_rule: "none",
        layout: LayoutSpec::CompilerFixed,
        numeric_range: Some(NumericRange {
            min: "-1.7976931348623157e+308",
            max: "1.7976931348623157e+308",
            representation: "ieee754_binary64",
        }),
        summary: "Strict IEEE-754 binary64 floating-point scalar with deterministic `std::math`.",
        notes: &["Fixed 8-byte layout (align 8)."],
    },
    TypeDescriptor {
        id: "i128",
        aliases: &["int128"],
        category: "primitive_scalar",
        status: "supported",
        availability: "runtime_and_contract",
        generic_params: &[],
        region_rule: "none",
        layout: LayoutSpec::CompilerFixed,
        numeric_range: Some(NumericRange {
            min: "-170141183460469231731687303715884105728",
            max: "170141183460469231731687303715884105727",
            representation: "twos_complement_signed_128",
        }),
        summary: "Signed 128-bit integer (Spec v0.3 §7) with target-independent two-word lowering.",
        notes: &[
            "Fixed 16-byte layout (align 8) across all profiles with zero compiler-rt libcalls.",
            "Exact 256-bit rational verification bounds in `trout-verify` and `trout-kernel`.",
        ],
    },
    TypeDescriptor {
        id: "i16",
        aliases: &["int16"],
        category: "primitive_scalar",
        status: "supported",
        availability: "runtime_and_contract",
        generic_params: &[],
        region_rule: "none",
        layout: LayoutSpec::CompilerFixed,
        numeric_range: Some(NumericRange {
            min: "-32768",
            max: "32767",
            representation: "twos_complement_signed_16",
        }),
        summary: "Signed 16-bit integer.",
        notes: &["Fixed 2-byte layout (align 2)."],
    },
    TypeDescriptor {
        id: "i32",
        aliases: &["int32"],
        category: "primitive_scalar",
        status: "supported",
        availability: "runtime_and_contract",
        generic_params: &[],
        region_rule: "none",
        layout: LayoutSpec::CompilerFixed,
        numeric_range: Some(NumericRange {
            min: "-2147483648",
            max: "2147483647",
            representation: "twos_complement_signed_32",
        }),
        summary: "Signed 32-bit integer.",
        notes: &["Fixed 4-byte layout (align 4)."],
    },
    TypeDescriptor {
        id: "i64",
        aliases: &["int64"],
        category: "primitive_scalar",
        status: "supported",
        availability: "runtime_and_contract",
        generic_params: &[],
        region_rule: "none",
        layout: LayoutSpec::CompilerFixed,
        numeric_range: Some(NumericRange {
            min: "-9223372036854775808",
            max: "9223372036854775807",
            representation: "twos_complement_signed_64",
        }),
        summary: "Default signed 64-bit integer with overflow-checked arithmetic by default.",
        notes: &[
            "Fixed 8-byte layout (align 8) on all targets, including Wasm32 and Windows LLP64.",
        ],
    },
    TypeDescriptor {
        id: "i8",
        aliases: &["int8"],
        category: "primitive_scalar",
        status: "supported",
        availability: "runtime_and_contract",
        generic_params: &[],
        region_rule: "none",
        layout: LayoutSpec::CompilerFixed,
        numeric_range: Some(NumericRange {
            min: "-128",
            max: "127",
            representation: "twos_complement_signed_8",
        }),
        summary: "Signed 8-bit integer.",
        notes: &["Fixed 1-byte layout (align 1)."],
    },
    TypeDescriptor {
        id: "int",
        aliases: &["math-int"],
        category: "verification_only",
        status: "supported",
        availability: "contract_only",
        generic_params: &[],
        region_rule: "none",
        layout: LayoutSpec::Abstract {
            note: "Verification-only unbounded mathematical integer; has no `primitive_layout` entry and is rejected in runtime-checked `@unverified` contracts (V0302).",
        },
        numeric_range: Some(NumericRange {
            min: "-infinity",
            max: "+infinity",
            representation: "unbounded_mathematical_integer",
        }),
        summary: "Unbounded mathematical integer for `spec`, `ghost fn`, `req`, `ens`, `inv`, and `dec` clauses only.",
        notes: &[
            "Never overflows; has no fixed runtime memory layout (`primitive_layout(\"int\") == None`).",
            "Casting to `int` inside a runtime-checked `@unverified` contract is rejected with `V0302`.",
        ],
    },
    TypeDescriptor {
        id: "isize",
        aliases: &[],
        category: "primitive_scalar",
        status: "restricted",
        availability: "runtime_and_contract",
        generic_params: &[],
        region_rule: "none",
        layout: LayoutSpec::Unknown {
            note: "Audit discrepancy (#273): `isize` is absent from `trout_syntax::is_primitive_type` and `trout_check::layout::primitive_layout` (returns `None`), though listed in `is_builtin_receiver_type`, checker/MIR, and Spec v0.3 §4. Prefer `i64` for guaranteed portable layout.",
        },
        numeric_range: None,
        summary: "Partially wired signed pointer-word integer name without a defined `primitive_layout` entry.",
        notes: &[
            "No runtime layout is guaranteed or invented here; use `i64` for portable signed 64-bit values.",
        ],
    },
    TypeDescriptor {
        id: "real",
        aliases: &["math-real"],
        category: "verification_only",
        status: "supported",
        availability: "contract_only",
        generic_params: &[],
        region_rule: "none",
        layout: LayoutSpec::Abstract {
            note: "Verification-only mathematical real number; erased at runtime and rejected in runtime value positions.",
        },
        numeric_range: Some(NumericRange {
            min: "-infinity",
            max: "+infinity",
            representation: "unbounded_mathematical_real",
        }),
        summary: "Exact mathematical real number for contracts and `ghost fn` specifications only.",
        notes: &["Distinct from IEEE-754 `f32`/`f64`; has no runtime memory layout."],
    },
    TypeDescriptor {
        id: "u128",
        aliases: &["uint128"],
        category: "primitive_scalar",
        status: "supported",
        availability: "runtime_and_contract",
        generic_params: &[],
        region_rule: "none",
        layout: LayoutSpec::CompilerFixed,
        numeric_range: Some(NumericRange {
            min: "0",
            max: "340282366920938463463374607431768211455",
            representation: "unsigned_128",
        }),
        summary: "Unsigned 128-bit integer (Spec v0.3 §7) with target-independent two-word lowering.",
        notes: &[
            "Fixed 16-byte layout (align 8) across all profiles with zero compiler-rt libcalls.",
        ],
    },
    TypeDescriptor {
        id: "u16",
        aliases: &["uint16"],
        category: "primitive_scalar",
        status: "supported",
        availability: "runtime_and_contract",
        generic_params: &[],
        region_rule: "none",
        layout: LayoutSpec::CompilerFixed,
        numeric_range: Some(NumericRange {
            min: "0",
            max: "65535",
            representation: "unsigned_16",
        }),
        summary: "Unsigned 16-bit integer.",
        notes: &["Fixed 2-byte layout (align 2)."],
    },
    TypeDescriptor {
        id: "u32",
        aliases: &["uint32"],
        category: "primitive_scalar",
        status: "supported",
        availability: "runtime_and_contract",
        generic_params: &[],
        region_rule: "none",
        layout: LayoutSpec::CompilerFixed,
        numeric_range: Some(NumericRange {
            min: "0",
            max: "4294967295",
            representation: "unsigned_32",
        }),
        summary: "Unsigned 32-bit integer.",
        notes: &["Fixed 4-byte layout (align 4)."],
    },
    TypeDescriptor {
        id: "u64",
        aliases: &["uint64"],
        category: "primitive_scalar",
        status: "supported",
        availability: "runtime_and_contract",
        generic_params: &[],
        region_rule: "none",
        layout: LayoutSpec::CompilerFixed,
        numeric_range: Some(NumericRange {
            min: "0",
            max: "18446744073709551615",
            representation: "unsigned_64",
        }),
        summary: "Unsigned 64-bit integer.",
        notes: &["Fixed 8-byte layout (align 8)."],
    },
    TypeDescriptor {
        id: "u8",
        aliases: &["uint8", "byte"],
        category: "primitive_scalar",
        status: "supported",
        availability: "runtime_and_contract",
        generic_params: &[],
        region_rule: "none",
        layout: LayoutSpec::CompilerFixed,
        numeric_range: Some(NumericRange {
            min: "0",
            max: "255",
            representation: "unsigned_8",
        }),
        summary: "Unsigned 8-bit octet.",
        notes: &["Fixed 1-byte layout (align 1); element type of `Bytes`."],
    },
    TypeDescriptor {
        id: "unit",
        aliases: &["()"],
        category: "primitive_scalar",
        status: "supported",
        availability: "runtime_and_contract",
        generic_params: &[],
        region_rule: "none",
        layout: LayoutSpec::CompilerFixed,
        numeric_range: None,
        summary: "Zero-sized unit type (`size = 0, align = 1`) representing the absence of a payload.",
        notes: &[
            "Explicitly zero-sized (`layout.kind = \"fixed\"`, `size_bytes = 0`), distinct from `unknown` (`null`).",
        ],
    },
    TypeDescriptor {
        id: "usize",
        aliases: &[],
        category: "primitive_scalar",
        status: "supported",
        availability: "runtime_and_contract",
        generic_params: &[],
        region_rule: "none",
        layout: LayoutSpec::CompilerFixed,
        numeric_range: Some(NumericRange {
            min: "0",
            max: "18446744073709551615",
            representation: "unsigned_64_trout_word",
        }),
        summary: "Unsigned 64-bit Trout size word (`size = 8, align = 8` on every target profile, including Wasm32 and Windows LLP64).",
        notes: &[
            "Distinct from platform C ABI pointer (`4` bytes on Wasm32) and C `long` (`4` bytes on Windows LLP64 and Wasm32).",
        ],
    },
];

/// Returns whether `id` is a canonical type ID in the D04 catalog (used by D07 `builtins`).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn has_type_id(id: &str) -> bool {
    TYPES.iter().any(|t| t.id == id)
}

fn str_array_json(items: &[&str]) -> JsonVal {
    JsonVal::Array(
        items
            .iter()
            .map(|s| JsonVal::Str((*s).to_string()))
            .collect(),
    )
}

fn fixed_layout_across_targets(name: &str) -> Option<TypeLayout> {
    let first = primitive_layout_for_target(name, TargetProfile::ALL[0])?;
    for target in &TargetProfile::ALL[1..] {
        let next = primitive_layout_for_target(name, *target)?;
        debug_assert_eq!(
            first, next,
            "Trout primitive `{name}` layout must stay uniform across targets"
        );
    }
    Some(first)
}

fn layout_to_json(t: &TypeDescriptor) -> JsonVal {
    let mut obj = BTreeMap::new();
    match t.layout {
        LayoutSpec::CompilerFixed => {
            let tl = fixed_layout_across_targets(t.id)
                .expect("CompilerFixed type must exist in primitive_layout_for_target");
            obj.insert("align_bytes".into(), JsonVal::Int(i128::from(tl.align)));
            obj.insert("kind".into(), JsonVal::Str("fixed".into()));
            obj.insert("note".into(), JsonVal::Null);
            obj.insert("size_bytes".into(), JsonVal::Int(i128::from(tl.size)));
            obj.insert("target_uniform".into(), JsonVal::Bool(true));
        }
        LayoutSpec::ParameterDependent { note } => {
            obj.insert("align_bytes".into(), JsonVal::Null);
            obj.insert("kind".into(), JsonVal::Str("parameter_dependent".into()));
            obj.insert("note".into(), JsonVal::Str(note.into()));
            obj.insert("size_bytes".into(), JsonVal::Null);
            obj.insert("target_uniform".into(), JsonVal::Bool(false));
        }
        LayoutSpec::Abstract { note } => {
            obj.insert("align_bytes".into(), JsonVal::Null);
            obj.insert("kind".into(), JsonVal::Str("abstract".into()));
            obj.insert("note".into(), JsonVal::Str(note.into()));
            obj.insert("size_bytes".into(), JsonVal::Null);
            obj.insert("target_uniform".into(), JsonVal::Bool(false));
        }
        LayoutSpec::Unknown { note } => {
            obj.insert("align_bytes".into(), JsonVal::Null);
            obj.insert("kind".into(), JsonVal::Str("unknown".into()));
            obj.insert("note".into(), JsonVal::Str(note.into()));
            obj.insert("size_bytes".into(), JsonVal::Null);
            obj.insert("target_uniform".into(), JsonVal::Bool(false));
        }
    }
    JsonVal::Object(obj)
}

fn numeric_range_to_json(range: Option<NumericRange>) -> JsonVal {
    match range {
        Some(r) => {
            let mut obj = BTreeMap::new();
            obj.insert("max".into(), JsonVal::Str(r.max.into()));
            obj.insert("min".into(), JsonVal::Str(r.min.into()));
            obj.insert(
                "representation".into(),
                JsonVal::Str(r.representation.into()),
            );
            JsonVal::Object(obj)
        }
        None => JsonVal::Null,
    }
}

fn type_to_json(t: &TypeDescriptor) -> JsonVal {
    let mut aliases: Vec<&str> = t.aliases.to_vec();
    aliases.sort_unstable();
    aliases.dedup();
    let mut obj = BTreeMap::new();
    obj.insert("aliases".into(), str_array_json(&aliases));
    obj.insert("availability".into(), JsonVal::Str(t.availability.into()));
    obj.insert("category".into(), JsonVal::Str(t.category.into()));
    obj.insert("generic_params".into(), str_array_json(t.generic_params));
    obj.insert("id".into(), JsonVal::Str(t.id.into()));
    obj.insert(
        "is_builtin_receiver".into(),
        JsonVal::Bool(is_builtin_receiver_type(t.id)),
    );
    obj.insert(
        "is_parser_primitive".into(),
        JsonVal::Bool(is_primitive_type(t.id)),
    );
    obj.insert("layout".into(), layout_to_json(t));
    obj.insert("notes".into(), str_array_json(t.notes));
    obj.insert(
        "numeric_range".into(),
        numeric_range_to_json(t.numeric_range),
    );
    obj.insert("region_rule".into(), JsonVal::Str(t.region_rule.into()));
    obj.insert("status".into(), JsonVal::Str(t.status.into()));
    obj.insert("summary".into(), JsonVal::Str(t.summary.into()));
    JsonVal::Object(obj)
}

fn target_word_comparison_json() -> JsonVal {
    let usize_tl = fixed_layout_across_targets("usize").expect("usize layout");
    let str_tl = fixed_layout_across_targets("Str").expect("Str layout");
    JsonVal::Array(
        TargetProfile::ALL
            .into_iter()
            .map(|p| {
                let mut obj = BTreeMap::new();
                obj.insert(
                    "c_long_bytes".into(),
                    JsonVal::Int(i128::from(p.c_long.size)),
                );
                obj.insert(
                    "c_pointer_bytes".into(),
                    JsonVal::Int(i128::from(p.pointer.size)),
                );
                obj.insert("triple".into(), JsonVal::Str(p.triple.into()));
                obj.insert(
                    "trout_str_bytes".into(),
                    JsonVal::Int(i128::from(str_tl.size)),
                );
                obj.insert(
                    "trout_usize_bytes".into(),
                    JsonVal::Int(i128::from(usize_tl.size)),
                );
                JsonVal::Object(obj)
            })
            .collect(),
    )
}

fn format_layout_short(t: &TypeDescriptor) -> String {
    match t.layout {
        LayoutSpec::CompilerFixed => {
            let tl = fixed_layout_across_targets(t.id).unwrap();
            format!("size={}B align={}B", tl.size, tl.align)
        }
        LayoutSpec::ParameterDependent { .. } => "parameter_dependent".to_string(),
        LayoutSpec::Abstract { .. } => "abstract (no runtime layout)".to_string(),
        LayoutSpec::Unknown { .. } => "unknown".to_string(),
    }
}

fn render_types_list_text() -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "TROUT TYPES (POOL_SLICE_OVERHEAD = {} bytes):\n",
        POOL_SLICE_OVERHEAD
    ));
    for t in TYPES {
        let gens = if t.generic_params.is_empty() {
            String::new()
        } else {
            format!("[{}]", t.generic_params.join(", "))
        };
        let label = format!("{}{}", t.id, gens);
        out.push_str(&format!(
            "  {:<22} {:<17} {:<28} {}\n",
            label,
            t.category,
            format_layout_short(t),
            t.summary
        ));
    }
    out.push_str("\nTROUT WORDS VS PLATFORM C ABI:\n");
    for p in TargetProfile::ALL {
        out.push_str(&format!(
            "  {:<26} trout_usize=8B trout_Str=16B | c_ptr={}B c_long={}B\n",
            p.triple, p.pointer.size, p.c_long.size
        ));
    }
    out.push_str("\nRun `trout describe types <name>` (or add `--json`) for full bounds, region rules, and notes.\n");
    out
}

fn render_type_item_text(t: &TypeDescriptor) -> String {
    let mut out = format!("Type: {}", t.id);
    if !t.generic_params.is_empty() {
        out.push_str(&format!("[{}]", t.generic_params.join(", ")));
    }
    out.push('\n');
    out.push_str(&format!(
        "Category: {} (status: {}, availability: {})\n",
        t.category, t.status, t.availability
    ));
    out.push_str(&format!("Layout: {}\n", format_layout_short(t)));
    match t.layout {
        LayoutSpec::ParameterDependent { note }
        | LayoutSpec::Abstract { note }
        | LayoutSpec::Unknown { note } => {
            out.push_str(&format!("Layout note: {note}\n"));
        }
        LayoutSpec::CompilerFixed => {}
    }
    if let Some(r) = t.numeric_range {
        out.push_str(&format!(
            "Range: {} ..= {} ({})\n",
            r.min, r.max, r.representation
        ));
    }
    out.push_str(&format!("Region rule: {}\n", t.region_rule));
    out.push_str(&format!(
        "Compiler classification: parser_primitive={}, builtin_receiver={}\n",
        is_primitive_type(t.id),
        is_builtin_receiver_type(t.id)
    ));
    out.push_str(&format!("Summary: {}\n", t.summary));
    if !t.notes.is_empty() {
        out.push_str("Notes:\n");
        for n in t.notes {
            out.push_str(&format!("  - {n}\n"));
        }
    }
    out
}

fn list_types() -> TopicContent {
    let mut results = BTreeMap::new();
    results.insert(
        "pool_slice_overhead_bytes".into(),
        JsonVal::Int(i128::from(POOL_SLICE_OVERHEAD)),
    );
    results.insert(
        "target_word_comparison".into(),
        target_word_comparison_json(),
    );
    results.insert(
        "types".into(),
        JsonVal::Array(TYPES.iter().map(type_to_json).collect()),
    );
    TopicContent {
        results_json: JsonVal::Object(results),
        text_body: render_types_list_text(),
    }
}

fn lookup_type(selector: &str) -> ItemLookup {
    match resolve_with_aliases(selector, TYPES, |t| t.id, |t| t.aliases) {
        AliasMatch::Exact(id) | AliasMatch::Alias(id) => {
            let t = TYPES
                .iter()
                .find(|x| x.id == id)
                .expect("resolved type id must exist");
            let mut results = BTreeMap::new();
            results.insert("entry_kind".into(), JsonVal::Str("type".into()));
            results.insert("type".into(), type_to_json(t));
            ItemLookup::Found {
                canonical_id: t.id.to_string(),
                content: TopicContent {
                    results_json: JsonVal::Object(results),
                    text_body: render_type_item_text(t),
                },
            }
        }
        AliasMatch::Ambiguous(candidates) => ItemLookup::Ambiguous { candidates },
        AliasMatch::NotFound => ItemLookup::NotFound,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use trout_check::{CheckOptions, check_workspace};
    use trout_syntax::parse_source;

    #[test]
    fn fixed_layouts_match_compiler_api_across_every_target_profile() {
        let mut ids: Vec<&str> = TYPES.iter().map(|t| t.id).collect();
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        assert_eq!(ids, sorted, "TYPES must stay sorted by id");
        ids.dedup();
        assert_eq!(ids.len(), TYPES.len(), "duplicate type id");

        for t in TYPES {
            if matches!(t.layout, LayoutSpec::CompilerFixed) {
                for profile in TargetProfile::ALL {
                    let tl = primitive_layout_for_target(t.id, profile).unwrap_or_else(|| {
                        panic!(
                            "missing compiler layout for `{}` on {}",
                            t.id, profile.triple
                        )
                    });
                    assert!(tl.align >= 1);
                }
            }
        }

        // Explicitly check i64, usize, unit (0-sized, distinct from unknown), Str, and StackPool on all targets.
        for profile in TargetProfile::ALL {
            assert_eq!(
                primitive_layout_for_target("i64", profile),
                Some(TypeLayout { size: 8, align: 8 })
            );
            assert_eq!(
                primitive_layout_for_target("usize", profile),
                Some(TypeLayout { size: 8, align: 8 })
            );
            assert_eq!(
                primitive_layout_for_target("unit", profile),
                Some(TypeLayout { size: 0, align: 1 })
            );
            assert_eq!(
                primitive_layout_for_target("Str", profile),
                Some(TypeLayout { size: 16, align: 8 })
            );
            assert_eq!(
                primitive_layout_for_target("StackPool", profile),
                Some(TypeLayout { size: 32, align: 8 })
            );
        }

        // Wasm32 C pointer is 4B and Windows LLP64 c_long is 4B while Trout usize stays 8B.
        assert_eq!(TargetProfile::WASM32_WASIP1.pointer.size, 4);
        assert_eq!(TargetProfile::WINDOWS_X64.c_long.size, 4);
    }

    #[test]
    fn exact_128bit_bounds_verification_only_types_and_isize_audit() {
        let find = |id: &str| TYPES.iter().find(|t| t.id == id).unwrap();

        let i128_t = find("i128");
        let r_i128 = i128_t.numeric_range.unwrap();
        assert_eq!(r_i128.min, i128::MIN.to_string());
        assert_eq!(r_i128.max, i128::MAX.to_string());

        let u128_t = find("u128");
        let r_u128 = u128_t.numeric_range.unwrap();
        assert_eq!(r_u128.min, u128::MIN.to_string());
        assert_eq!(r_u128.max, u128::MAX.to_string());

        // `unit` is zero-sized fixed layout; `int`/`real` are contract-only abstract; `isize` is unknown.
        let unit_json = layout_to_json(find("unit"));
        assert_eq!(
            unit_json,
            JsonVal::Object(BTreeMap::from([
                ("align_bytes".into(), JsonVal::Int(1)),
                ("kind".into(), JsonVal::Str("fixed".into())),
                ("note".into(), JsonVal::Null),
                ("size_bytes".into(), JsonVal::Int(0)),
                ("target_uniform".into(), JsonVal::Bool(true)),
            ]))
        );

        for spec_ty in ["int", "real"] {
            let entry = find(spec_ty);
            assert_eq!(entry.availability, "contract_only");
            assert!(matches!(entry.layout, LayoutSpec::Abstract { .. }));
            assert!(is_primitive_type(spec_ty));
            assert!(!is_builtin_receiver_type(spec_ty));
            assert_eq!(
                primitive_layout_for_target(spec_ty, TargetProfile::LINUX_X64),
                None
            );
        }

        // `isize` audit: no invented layout.
        let isize_t = find("isize");
        assert_eq!(isize_t.status, "restricted");
        assert!(matches!(isize_t.layout, LayoutSpec::Unknown { .. }));
        assert!(!is_primitive_type("isize"));
        assert!(is_builtin_receiver_type("isize"));
        assert_eq!(
            primitive_layout_for_target("isize", TargetProfile::LINUX_X64),
            None
        );

        // Generic forms report explicit generic parameters.
        assert_eq!(find("Option").generic_params, &["T"]);
        assert_eq!(find("Result").generic_params, &["T", "E"]);
        assert_eq!(find("Slice").generic_params, &["T"]);
        assert_eq!(find("TaskGroup").generic_params, &["In", "Out", "E"]);

        // Type ID helper used by D07 builtins.
        assert!(has_type_id("i64"));
        assert!(has_type_id("Str"));
        assert!(!has_type_id("NoSuchType"));
    }

    #[test]
    fn representative_types_match_accepted_and_rejected_source_fixtures() {
        // Accepted: i128, u128, f32, Option[i64], Result[i64, PoolFull], Str @p, and ghost int/real.
        let accepted = r#"
pub ghost fn nonneg_math(n: int, r: real) -> bool {
    n >= 0
}
pub fn accepted_types(a: i128, b: u128, c: f32, s: Str @p, mut p: @stack) -> Result[Option[i64], PoolFull] ! Alloc(p) {
    let _x = a
    let _y = b
    let _z = c
    let _len = s.len
    let _buf = p.try_alloc_slice[u8](4, 0)?
    Ok(Some(1))
}
"#;
        let file = parse_source(accepted).unwrap();
        let checked = check_workspace(&[file], &[], CheckOptions::default());
        assert!(
            checked.diagnostics.is_empty(),
            "expected accepted fixture to check cleanly: {:?}",
            checked.diagnostics
        );

        // Rejected 1: verification-only `int` cast in a runtime-checked `@unverified` contract emits V0302.
        let rejected_int = "@unverified\npub fn bad_contract(x: i64) -> i64\n  ens (ret as int) >= 0\n{\n    x\n}\n";
        let bad_file = parse_source(rejected_int).unwrap();
        let bad_checked = check_workspace(&[bad_file], &[], CheckOptions::default());
        assert!(
            bad_checked.diagnostics.iter().any(|d| d.code == "V0302"),
            "expected V0302 for `int` in runtime-checked contract, got {:?}",
            bad_checked.diagnostics
        );

        // Rejected 2: bitwise complement on non-integer `bool` emits E0216.
        let rejected_bool = "pub fn bad_bit(b: bool) -> bool { ~b }\n";
        let bad_bool_file = parse_source(rejected_bool).unwrap();
        let bad_bool_checked = check_workspace(&[bad_bool_file], &[], CheckOptions::default());
        assert!(
            bad_bool_checked
                .diagnostics
                .iter()
                .any(|d| d.code == "E0216"),
            "expected E0216 for `~bool`, got {:?}",
            bad_bool_checked.diagnostics
        );
    }
}
