//! `trout describe builtins [item]` — audited public language builtins, compiler intrinsics,
//! verification intrinsics, and reviewed internal exclusions.
//!
//! All data is static and compiled into `trout-cli` so compiler checking and MIR lowering
//! incur zero documentation allocations or dispatch overhead. Referenced type IDs are
//! validated against [`crate::describe_types::has_type_id`].

use std::collections::BTreeMap;
use trout_core::JsonVal;

use crate::describe_cmd::{
    AliasMatch, ItemLookup, TopicContent, TopicHandler, TopicSummary, resolve_with_aliases,
};

pub(crate) const TOPIC_HANDLER: TopicHandler = TopicHandler {
    meta: TopicSummary {
        id: "builtins",
        title: "Public Builtins, Compiler Intrinsics, and Verification Intrinsics",
        summary: "Audited public language builtins, bit intrinsics (method and core:: forms), pool/view primitives, and contract intrinsics.",
        aliases: &["builtin", "intrinsics", "intrinsic"],
    },
    list: list_builtins,
    lookup: lookup_builtin,
};

const ALL_INT_TYPES: &[&str] = &[
    "i8", "i16", "i32", "i64", "i128", "isize", "u8", "u16", "u32", "u64", "u128", "usize",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CallForm {
    pub(crate) form: &'static str,
    pub(crate) spelling: &'static str,
    pub(crate) receiver: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BuiltinParam {
    pub(crate) name: &'static str,
    pub(crate) mode: &'static str,
    pub(crate) type_expr: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BuiltinOverload {
    pub(crate) form: &'static str,
    pub(crate) receiver: Option<&'static str>,
    pub(crate) params: &'static [BuiltinParam],
    pub(crate) return_type: &'static str,
    pub(crate) return_note: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BuiltinExample {
    pub(crate) title: &'static str,
    pub(crate) kind: &'static str,
    pub(crate) expected: &'static str,
    pub(crate) expected_code: Option<&'static str>,
    pub(crate) code: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BuiltinDescriptor {
    pub(crate) id: &'static str,
    pub(crate) aliases: &'static [&'static str],
    pub(crate) category: &'static str,
    pub(crate) status: &'static str,
    pub(crate) availability: &'static str,
    pub(crate) call_forms: &'static [CallForm],
    pub(crate) overloads: &'static [BuiltinOverload],
    pub(crate) effects: &'static [&'static str],
    pub(crate) constraints: &'static str,
    pub(crate) verification_restrictions: &'static str,
    pub(crate) target_restrictions: &'static [&'static str],
    pub(crate) trap_behavior: &'static str,
    pub(crate) referenced_type_ids: &'static [&'static str],
    pub(crate) summary: &'static str,
    pub(crate) notes: &'static [&'static str],
    pub(crate) examples: &'static [BuiltinExample],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExcludedInternalCategory {
    pub(crate) category: &'static str,
    pub(crate) scope: &'static str,
    pub(crate) reason: &'static str,
    pub(crate) public_alternative: &'static str,
}

pub(crate) const EXCLUDED_INTERNAL_CATEGORIES: &[ExcludedInternalCategory] = &[
    ExcludedInternalCategory {
        category: "stdlib_host_bridges",
        scope: "Internal `core::*` host-op primitives (I/O, filesystem, networking, TLS, clock, random, process, threads, crypto, compression, and slice/float helper bridges)",
        reason: "Internal implementation bridges backing bundled `std::*` modules; not part of the stable public user language surface.",
        public_alternative: "Import the corresponding `std::*` module (for example `std::fs`, `std::net`, `std::math`, `std::crypto`, `std::slice`, `std::str`).",
    },
    ExcludedInternalCategory {
        category: "runtime_c_abi_symbols",
        scope: "Compiled C runtime archive symbols and compiler-generated lowering helpers",
        reason: "Private ABI and codegen implementation details; never supported for direct calls from Trout source.",
        public_alternative: "Use high-level language constructs, public builtins, or `std::*` modules.",
    },
    ExcludedInternalCategory {
        category: "wasm_host_print_imports",
        scope: "Typed print lowering aliases (`print_i64`, `print_f64`, `print_str`) and free view-equality helpers (`str_eq`, `bytes_eq`)",
        reason: "Internal/legacy lowering helpers superseded by overloaded `println(...)`, `==`, and `.eq(...)`.",
        public_alternative: "Use `println(value)` for console output and `==` or `.eq(...)` for `Str`/`Bytes` comparison.",
    },
    ExcludedInternalCategory {
        category: "standard_library_modules",
        scope: "Library functions defined in `std/*.tr` (`std::math`, `std::str`, `std::bytes`, `std::collections`, `std::json`, `std::http`, etc.)",
        reason: "Library APIs live in standard modules rather than compiler-intrinsic dispatch.",
        public_alternative: "Inspect standard library signatures with `trout doc` or `docs/standard-library.md`.",
    },
];

pub(crate) const BUILTINS: &[BuiltinDescriptor] = &[
    BuiltinDescriptor {
        id: "ArenaPool::fixed",
        aliases: &["fixed"],
        category: "pool_builtin",
        status: "supported",
        availability: "runtime_and_contract",
        call_forms: &[CallForm {
            form: "qualified",
            spelling: "ArenaPool::fixed[T](cap)",
            receiver: None,
        }],
        overloads: &[BuiltinOverload {
            form: "qualified",
            receiver: None,
            params: &[BuiltinParam {
                name: "cap",
                mode: "in",
                type_expr: "i64",
            }],
            return_type: "ArenaPool",
            return_note: "Fixed-capacity stack-backed monotonic arena pool.",
        }],
        effects: &[],
        constraints: "Capacity `cap` must be a compile-time non-negative constant within target stack frame limits.",
        verification_restrictions: "none",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: &["ArenaPool", "i64"],
        summary: "Constructs a stack-backed fixed-capacity `ArenaPool`.",
        notes: &["Index handles (`p.Idx`) are path-dependent and checked statically (`E0215`)."],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "ArenaPool::try_push",
        aliases: &["try_push"],
        category: "pool_builtin",
        status: "supported",
        availability: "runtime_and_contract",
        call_forms: &[CallForm {
            form: "method",
            spelling: "pool.try_push(val)",
            receiver: Some("mut ArenaPool"),
        }],
        overloads: &[BuiltinOverload {
            form: "method",
            receiver: Some("mut ArenaPool"),
            params: &[BuiltinParam {
                name: "val",
                mode: "in",
                type_expr: "T",
            }],
            return_type: "Result[Idx, PoolFull]",
            return_note: "Returns `Ok(idx)` on success or `Err(PoolFull)` when full.",
        }],
        effects: &["Alloc(p)"],
        constraints: "Receiver must be a mutable `ArenaPool` (or `SlicePool`); value must match the pool element type.",
        verification_restrictions: "none",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: &["ArenaPool", "Result", "PoolFull"],
        summary: "Fallibly appends an element into an `ArenaPool` or `SlicePool`, returning an index handle or `PoolFull`.",
        notes: &["Non-trapping; leaves pool state unchanged on `Err(PoolFull)`."],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "Box::try_new_in",
        aliases: &["try_new_in"],
        category: "pool_builtin",
        status: "supported",
        availability: "runtime_only",
        call_forms: &[CallForm {
            form: "qualified",
            spelling: "Box::try_new_in(mut p, val)",
            receiver: None,
        }],
        overloads: &[BuiltinOverload {
            form: "qualified",
            receiver: None,
            params: &[
                BuiltinParam {
                    name: "p",
                    mode: "mut",
                    type_expr: "StackPool",
                },
                BuiltinParam {
                    name: "val",
                    mode: "in",
                    type_expr: "T",
                },
            ],
            return_type: "Result[Box[T] @p, PoolFull]",
            return_note: "Pool-scoped boxed value or `Err(PoolFull)`.",
        }],
        effects: &["Alloc(p)"],
        constraints: "First argument must be a mutable `@stack` pool.",
        verification_restrictions: "opaque_in_proofs",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: &["StackPool", "Result", "PoolFull"],
        summary: "Fallibly allocates a pool-scoped boxed value inside `StackPool` `p`.",
        notes: &["Lifetime of the boxed value is bounded by region `@p`."],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "Bytes::eq",
        aliases: &["eq"],
        category: "view_builtin",
        status: "supported",
        availability: "runtime_and_contract",
        call_forms: &[CallForm {
            form: "method",
            spelling: "b.eq(other)",
            receiver: Some("Bytes"),
        }],
        overloads: &[BuiltinOverload {
            form: "method",
            receiver: Some("Bytes"),
            params: &[BuiltinParam {
                name: "other",
                mode: "in",
                type_expr: "Bytes",
            }],
            return_type: "bool",
            return_note: "True if both byte views have identical length and contents.",
        }],
        effects: &[],
        constraints: "Both operands must be `Bytes` views.",
        verification_restrictions: "none",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: &["Bytes", "bool"],
        summary: "Compares two `Bytes` views for byte-for-byte equality.",
        notes: &["Ambiguous unqualified alias `eq` also matches `Str::eq`."],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "Bytes::from_str",
        aliases: &[],
        category: "view_builtin",
        status: "supported",
        availability: "runtime_only",
        call_forms: &[CallForm {
            form: "qualified",
            spelling: "Bytes::from_str(mut p, s)",
            receiver: None,
        }],
        overloads: &[BuiltinOverload {
            form: "qualified",
            receiver: None,
            params: &[
                BuiltinParam {
                    name: "p",
                    mode: "mut",
                    type_expr: "StackPool",
                },
                BuiltinParam {
                    name: "s",
                    mode: "in",
                    type_expr: "Str",
                },
            ],
            return_type: "Result[Bytes @p, PoolFull]",
            return_note: "Copies UTF-8 bytes of `s` into pool `p`.",
        }],
        effects: &["Alloc(p)"],
        constraints: "First argument must be a mutable `StackPool`; second argument must be a string literal or `Str`.",
        verification_restrictions: "opaque_in_proofs",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: &["StackPool", "Str", "Bytes", "Result", "PoolFull"],
        summary: "Fallibly copies a `Str` into a `Bytes @p` buffer allocated in `StackPool` `p`.",
        notes: &[],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "Bytes::into_str",
        aliases: &[],
        category: "view_builtin",
        status: "supported",
        availability: "runtime_only",
        call_forms: &[CallForm {
            form: "qualified",
            spelling: "Bytes::into_str(move b)",
            receiver: None,
        }],
        overloads: &[BuiltinOverload {
            form: "qualified",
            receiver: None,
            params: &[BuiltinParam {
                name: "b",
                mode: "move",
                type_expr: "MutSlice[u8]",
            }],
            return_type: "Result[Str @p, Str]",
            return_note: "Zero-copy UTF-8 validation and freeze of an owned unaliased byte buffer.",
        }],
        effects: &[],
        constraints: "Argument must be moved (`move b`) from a freshly owned unaliased `Bytes::try_alloc` buffer (`E0320`).",
        verification_restrictions: "opaque_in_proofs",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: &["MutSlice", "u8", "Result", "Str"],
        summary: "Validates UTF-8 in place and freezes a moved, unaliased byte buffer into an immutable `Str @p` with zero extra allocation.",
        notes: &["Anti-aliasing and move-once discipline are statically checked (`E0320`)."],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "Bytes::into_str_prefix",
        aliases: &[],
        category: "view_builtin",
        status: "supported",
        availability: "runtime_only",
        call_forms: &[CallForm {
            form: "qualified",
            spelling: "Bytes::into_str_prefix(move b, len)",
            receiver: None,
        }],
        overloads: &[BuiltinOverload {
            form: "qualified",
            receiver: None,
            params: &[
                BuiltinParam {
                    name: "b",
                    mode: "move",
                    type_expr: "MutSlice[u8]",
                },
                BuiltinParam {
                    name: "len",
                    mode: "in",
                    type_expr: "i64",
                },
            ],
            return_type: "Result[Str @p, Str]",
            return_note: "Zero-copy UTF-8 validation and freeze of the first `len` bytes.",
        }],
        effects: &[],
        constraints: "Buffer `b` must be moved (`move b`) and unaliased (`E0320`); `0 <= len <= b.len`.",
        verification_restrictions: "opaque_in_proofs",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: &["MutSlice", "u8", "i64", "Result", "Str"],
        summary: "Validates UTF-8 on the first `len` bytes of a moved, unaliased buffer and freezes it into `Str @p` without copying.",
        notes: &[],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "Bytes::len",
        aliases: &["len"],
        category: "view_builtin",
        status: "supported",
        availability: "runtime_and_contract",
        call_forms: &[CallForm {
            form: "method",
            spelling: "b.len()",
            receiver: Some("Bytes"),
        }],
        overloads: &[BuiltinOverload {
            form: "method",
            receiver: Some("Bytes"),
            params: &[],
            return_type: "i64",
            return_note: "Non-negative byte length of the `Bytes` view.",
        }],
        effects: &[],
        constraints: "Takes 0 arguments; `.len` field access is also supported.",
        verification_restrictions: "none",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: &["Bytes", "i64"],
        summary: "Returns the byte length of a `Bytes` view.",
        notes: &["Ambiguous unqualified alias `len` also matches `Str::len`."],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "Bytes::try_alloc",
        aliases: &[],
        category: "view_builtin",
        status: "supported",
        availability: "runtime_only",
        call_forms: &[CallForm {
            form: "qualified",
            spelling: "Bytes::try_alloc(mut p, len)",
            receiver: None,
        }],
        overloads: &[BuiltinOverload {
            form: "qualified",
            receiver: None,
            params: &[
                BuiltinParam {
                    name: "p",
                    mode: "mut",
                    type_expr: "StackPool",
                },
                BuiltinParam {
                    name: "len",
                    mode: "in",
                    type_expr: "i64",
                },
            ],
            return_type: "Result[MutSlice[u8] @p, PoolFull]",
            return_note: "Zero-initialized mutable byte slice or `Err(PoolFull)`.",
        }],
        effects: &["Alloc(p)"],
        constraints: "First argument must be a mutable `StackPool`; `len >= 0`.",
        verification_restrictions: "opaque_in_proofs",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: &["StackPool", "i64", "Result", "MutSlice", "u8", "PoolFull"],
        summary: "Fallibly allocates a mutable byte buffer of length `len` in `StackPool` `p`.",
        notes: &["Pairs with `Bytes::into_str(move b)` for zero-copy UTF-8 string construction."],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "MutSlice::freeze",
        aliases: &["freeze"],
        category: "view_builtin",
        status: "supported",
        availability: "runtime_and_contract",
        call_forms: &[CallForm {
            form: "method",
            spelling: "xs.freeze()",
            receiver: Some("MutSlice[T]"),
        }],
        overloads: &[BuiltinOverload {
            form: "method",
            receiver: Some("MutSlice[T]"),
            params: &[],
            return_type: "Slice[T] @p",
            return_note: "Zero-cost immutable view preserving element contents and region `@p`.",
        }],
        effects: &[],
        constraints: "Takes 0 arguments.",
        verification_restrictions: "none",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: &["MutSlice", "Slice"],
        summary: "Freezes a mutable `MutSlice[T] @p` into an immutable `Slice[T] @p` at zero runtime cost.",
        notes: &["Preserves MVS immutability and region tag `@p`."],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "SlicePool::fixed",
        aliases: &["fixed"],
        category: "pool_builtin",
        status: "supported",
        availability: "runtime_and_contract",
        call_forms: &[CallForm {
            form: "qualified",
            spelling: "SlicePool::fixed[T](cap)",
            receiver: None,
        }],
        overloads: &[BuiltinOverload {
            form: "qualified",
            receiver: None,
            params: &[BuiltinParam {
                name: "cap",
                mode: "in",
                type_expr: "i64",
            }],
            return_type: "SlicePool",
            return_note: "Fixed-capacity transactional slice pool.",
        }],
        effects: &[],
        constraints: "Capacity `cap` must be a compile-time non-negative constant within target stack frame limits.",
        verification_restrictions: "none",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: &["SlicePool", "i64"],
        summary: "Constructs a fixed-capacity transactional `SlicePool` supporting `mark` and `rollback_to`.",
        notes: &[],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "SlicePool::mark",
        aliases: &["mark"],
        category: "pool_builtin",
        status: "supported",
        availability: "runtime_and_contract",
        call_forms: &[CallForm {
            form: "method",
            spelling: "pool.mark()",
            receiver: Some("SlicePool"),
        }],
        overloads: &[BuiltinOverload {
            form: "method",
            receiver: Some("SlicePool"),
            params: &[],
            return_type: "DetachedSpan",
            return_note: "Opaque rollback watermark tied to the `SlicePool` instance.",
        }],
        effects: &[],
        constraints: "Takes 0 arguments.",
        verification_restrictions: "none",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: &["SlicePool", "DetachedSpan"],
        summary: "Captures a transactional cursor mark in a `SlicePool` for later `rollback_to`.",
        notes: &[],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "SlicePool::rollback_to",
        aliases: &["rollback_to"],
        category: "pool_builtin",
        status: "supported",
        availability: "runtime_and_contract",
        call_forms: &[CallForm {
            form: "method",
            spelling: "pool.rollback_to(mark)",
            receiver: Some("mut SlicePool"),
        }],
        overloads: &[BuiltinOverload {
            form: "method",
            receiver: Some("mut SlicePool"),
            params: &[BuiltinParam {
                name: "mark",
                mode: "in",
                type_expr: "DetachedSpan",
            }],
            return_type: "unit",
            return_note: "Resets cursor to `mark`; traps if `mark` belongs to a different pool or exceeds current length.",
        }],
        effects: &["Alloc(p)"],
        constraints: "`mark` must come from a prior `pool.mark()` on the same `SlicePool`.",
        verification_restrictions: "none",
        target_restrictions: &[],
        trap_behavior: "traps_on_invalid_mark",
        referenced_type_ids: &["SlicePool", "DetachedSpan", "unit"],
        summary: "Rolls back a `SlicePool` cursor to a previously recorded watermark.",
        notes: &["Traps with runtime trap code 107 if given an invalid or cross-pool mark."],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "SlotPool::fixed",
        aliases: &["fixed"],
        category: "pool_builtin",
        status: "supported",
        availability: "runtime_and_contract",
        call_forms: &[CallForm {
            form: "qualified",
            spelling: "SlotPool::fixed[T](cap)",
            receiver: None,
        }],
        overloads: &[BuiltinOverload {
            form: "qualified",
            receiver: None,
            params: &[BuiltinParam {
                name: "cap",
                mode: "in",
                type_expr: "i64",
            }],
            return_type: "SlotPool",
            return_note: "Fixed-capacity generational slot pool.",
        }],
        effects: &[],
        constraints: "Capacity `cap` must be a compile-time non-negative constant within target stack frame limits.",
        verification_restrictions: "none",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: &["SlotPool", "i64"],
        summary: "Constructs a fixed-capacity generational `SlotPool` preventing ABA handle reuse.",
        notes: &[],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "SlotPool::remove",
        aliases: &["remove"],
        category: "pool_builtin",
        status: "supported",
        availability: "runtime_and_contract",
        call_forms: &[CallForm {
            form: "method",
            spelling: "pool.remove(handle)",
            receiver: Some("mut SlotPool"),
        }],
        overloads: &[BuiltinOverload {
            form: "method",
            receiver: Some("mut SlotPool"),
            params: &[BuiltinParam {
                name: "handle",
                mode: "in",
                type_expr: "DetachedHandle",
            }],
            return_type: "Option[T]",
            return_note: "Returns `Some(val)` and bumps slot generation, or `None` if handle is stale.",
        }],
        effects: &["Alloc(p)"],
        constraints: "Handle must originate from the same `SlotPool`.",
        verification_restrictions: "none",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: &["SlotPool", "DetachedHandle", "Option"],
        summary: "Removes the live element referenced by a generational handle and retires the old generation.",
        notes: &["Subsequent lookups with the old handle safely return `None`."],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "SlotPool::try_insert",
        aliases: &["try_insert"],
        category: "pool_builtin",
        status: "supported",
        availability: "runtime_and_contract",
        call_forms: &[CallForm {
            form: "method",
            spelling: "pool.try_insert(val)",
            receiver: Some("mut SlotPool"),
        }],
        overloads: &[BuiltinOverload {
            form: "method",
            receiver: Some("mut SlotPool"),
            params: &[BuiltinParam {
                name: "val",
                mode: "in",
                type_expr: "T",
            }],
            return_type: "Result[DetachedHandle, PoolFull]",
            return_note: "Returns `Ok(handle)` with slot index + generation, or `Err(PoolFull)`.",
        }],
        effects: &["Alloc(p)"],
        constraints: "Value must match the `SlotPool` element type.",
        verification_restrictions: "none",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: &["SlotPool", "Result", "DetachedHandle", "PoolFull"],
        summary: "Fallibly inserts an element into a generational `SlotPool`.",
        notes: &[],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "StackPool::alloc_box",
        aliases: &["alloc_box"],
        category: "pool_builtin",
        status: "supported",
        availability: "runtime_only",
        call_forms: &[CallForm {
            form: "method",
            spelling: "p.alloc_box[dyn Spec](val)",
            receiver: Some("mut StackPool"),
        }],
        overloads: &[BuiltinOverload {
            form: "method",
            receiver: Some("mut StackPool"),
            params: &[BuiltinParam {
                name: "val",
                mode: "in",
                type_expr: "T",
            }],
            return_type: "Box[dyn Spec] @p",
            return_note: "Pool-allocated dynamic dispatch box bounded to region `@p`.",
        }],
        effects: &["Alloc(p)"],
        constraints: "Concrete value type `T` must implement `Spec`; pool must have sufficient remaining capacity.",
        verification_restrictions: "opaque_in_proofs",
        target_restrictions: &[],
        trap_behavior: "traps_on_pool_exhaustion",
        referenced_type_ids: &["StackPool"],
        summary: "Allocates a trait-object `Box[dyn Spec] @p` inside `StackPool` `p`, trapping if capacity is exhausted.",
        notes: &["Prefer `p.try_alloc_box` when capacity is not statically guaranteed."],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "StackPool::alloc_slice",
        aliases: &["alloc_slice"],
        category: "pool_builtin",
        status: "supported",
        availability: "runtime_and_contract",
        call_forms: &[CallForm {
            form: "method",
            spelling: "p.alloc_slice[T](len, init)",
            receiver: Some("mut StackPool"),
        }],
        overloads: &[BuiltinOverload {
            form: "method",
            receiver: Some("mut StackPool"),
            params: &[
                BuiltinParam {
                    name: "len",
                    mode: "in",
                    type_expr: "i64",
                },
                BuiltinParam {
                    name: "init",
                    mode: "in",
                    type_expr: "T",
                },
            ],
            return_type: "MutSlice[T] @p",
            return_note: "Mutable slice of `len` elements initialized to `init`.",
        }],
        effects: &["Alloc(p)"],
        constraints: "Verified callers must prove `p.remaining() >= layout_of[T](len)` (`V0101`).",
        verification_restrictions: "requires_proven_pool_capacity",
        target_restrictions: &[],
        trap_behavior: "traps_on_pool_exhaustion",
        referenced_type_ids: &["StackPool", "i64", "MutSlice"],
        summary: "Allocates a `MutSlice[T] @p` from `StackPool` `p`, requiring statically proven capacity in verified code.",
        notes: &["Consumes `layout_of[T](len)` bytes from `p.remaining()`."],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "StackPool::fixed",
        aliases: &["fixed"],
        category: "pool_builtin",
        status: "supported",
        availability: "runtime_and_contract",
        call_forms: &[CallForm {
            form: "qualified",
            spelling: "StackPool::fixed(bytes)",
            receiver: None,
        }],
        overloads: &[BuiltinOverload {
            form: "qualified",
            receiver: None,
            params: &[BuiltinParam {
                name: "bytes",
                mode: "in",
                type_expr: "i64",
            }],
            return_type: "StackPool",
            return_note: "Lexically scoped bump pool backed by stack storage.",
        }],
        effects: &[],
        constraints: "`bytes` must be a compile-time non-negative integer constant; declared via `pool p = StackPool::fixed(N)`.",
        verification_restrictions: "none",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: &["StackPool", "i64"],
        summary: "Creates a fixed-size stack-allocated `StackPool` without requiring `! Mem`.",
        notes: &["Deterministic O(1) teardown on scope exit."],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "StackPool::remaining",
        aliases: &["remaining"],
        category: "pool_builtin",
        status: "supported",
        availability: "runtime_and_contract",
        call_forms: &[CallForm {
            form: "method",
            spelling: "p.remaining()",
            receiver: Some("StackPool"),
        }],
        overloads: &[BuiltinOverload {
            form: "method",
            receiver: Some("StackPool"),
            params: &[],
            return_type: "i64",
            return_note: "Remaining allocatable byte capacity in pool `p`.",
        }],
        effects: &[],
        constraints: "Takes 0 arguments; tracked symbolically by the verifier in `req`/`ens`/`inv` clauses.",
        verification_restrictions: "none",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: &["StackPool", "i64"],
        summary: "Returns the remaining free capacity of a pool; tracked directly by the verifier alongside `layout_of[T](n)`.",
        notes: &["Also supported on `ArenaPool`, `SlicePool`, `SlotPool`, and `SharedPool`."],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "StackPool::try_alloc_box",
        aliases: &["try_alloc_box"],
        category: "pool_builtin",
        status: "supported",
        availability: "runtime_only",
        call_forms: &[CallForm {
            form: "method",
            spelling: "p.try_alloc_box[dyn Spec](val)",
            receiver: Some("mut StackPool"),
        }],
        overloads: &[BuiltinOverload {
            form: "method",
            receiver: Some("mut StackPool"),
            params: &[BuiltinParam {
                name: "val",
                mode: "in",
                type_expr: "T",
            }],
            return_type: "Result[Box[dyn Spec] @p, PoolFull]",
            return_note: "Returns `Ok(box)` or `Err(PoolFull)` without trapping.",
        }],
        effects: &["Alloc(p)"],
        constraints: "Concrete value type `T` must implement `Spec`.",
        verification_restrictions: "opaque_in_proofs",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: &["StackPool", "Result", "PoolFull"],
        summary: "Fallibly allocates a `Box[dyn Spec] @p` inside `StackPool` `p`.",
        notes: &[],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "StackPool::try_alloc_slice",
        aliases: &["try_alloc_slice"],
        category: "pool_builtin",
        status: "supported",
        availability: "runtime_and_contract",
        call_forms: &[CallForm {
            form: "method",
            spelling: "p.try_alloc_slice[T](len, init)",
            receiver: Some("mut StackPool"),
        }],
        overloads: &[BuiltinOverload {
            form: "method",
            receiver: Some("mut StackPool"),
            params: &[
                BuiltinParam {
                    name: "len",
                    mode: "in",
                    type_expr: "i64",
                },
                BuiltinParam {
                    name: "init",
                    mode: "in",
                    type_expr: "T",
                },
            ],
            return_type: "Result[MutSlice[T] @p, PoolFull]",
            return_note: "Returns `Ok(slice)` or `Err(PoolFull)` leaving `p.remaining()` unchanged.",
        }],
        effects: &["Alloc(p)"],
        constraints: "Non-negative `len`; default fallible pool allocation API.",
        verification_restrictions: "none",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: &["StackPool", "i64", "Result", "MutSlice", "PoolFull"],
        summary: "Fallibly allocates a `MutSlice[T] @p` from `StackPool` `p`, returning `Err(PoolFull)` if insufficient space remains.",
        notes: &["On `Err(PoolFull)`, `p.remaining() == old(p.remaining())`."],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "StackPool::try_reserve",
        aliases: &["try_reserve"],
        category: "pool_builtin",
        status: "supported",
        availability: "runtime_only",
        call_forms: &[CallForm {
            form: "qualified",
            spelling: "StackPool::try_reserve(bytes)",
            receiver: None,
        }],
        overloads: &[BuiltinOverload {
            form: "qualified",
            receiver: None,
            params: &[BuiltinParam {
                name: "bytes",
                mode: "in",
                type_expr: "i64",
            }],
            return_type: "Result[StackPool, PoolFull]",
            return_note: "Fallibly reserves virtual memory for a dynamic `StackPool`.",
        }],
        effects: &["Mem"],
        constraints: "Requires `! Mem`; capacity may be determined at runtime.",
        verification_restrictions: "opaque_in_proofs",
        target_restrictions: &["wasm32-unknown-unknown: no OS virtual memory reservation"],
        trap_behavior: "never",
        referenced_type_ids: &["StackPool", "i64", "Result", "PoolFull"],
        summary: "Fallibly reserves an OS-backed `StackPool` of runtime-determined byte capacity.",
        notes: &[],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "StackPool::try_split",
        aliases: &["try_split"],
        category: "pool_builtin",
        status: "supported",
        availability: "runtime_only",
        call_forms: &[CallForm {
            form: "method",
            spelling: "p.try_split(a_bytes, b_bytes)",
            receiver: Some("mut StackPool"),
        }],
        overloads: &[BuiltinOverload {
            form: "method",
            receiver: Some("mut StackPool"),
            params: &[
                BuiltinParam {
                    name: "a_bytes",
                    mode: "in",
                    type_expr: "i64",
                },
                BuiltinParam {
                    name: "b_bytes",
                    mode: "in",
                    type_expr: "i64",
                },
            ],
            return_type: "Result[(StackPool, StackPool), PoolFull]",
            return_note: "Disjoint child sub-pools carved from parent `p`, or `Err(PoolFull)`.",
        }],
        effects: &["Alloc(p)"],
        constraints: "`a_bytes >= 0`, `b_bytes >= 0`, and `a_bytes + b_bytes <= p.remaining()`.",
        verification_restrictions: "opaque_in_proofs",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: &["StackPool", "i64", "Result", "PoolFull"],
        summary: "Carves two disjoint sub-pools from `StackPool` `p` for parallel or structured subtasks.",
        notes: &[],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "StackPool::virtual",
        aliases: &[],
        category: "pool_builtin",
        status: "restricted",
        availability: "runtime_only",
        call_forms: &[CallForm {
            form: "qualified",
            spelling: "StackPool::virtual(bytes)",
            receiver: None,
        }],
        overloads: &[BuiltinOverload {
            form: "qualified",
            receiver: None,
            params: &[BuiltinParam {
                name: "bytes",
                mode: "in",
                type_expr: "i64",
            }],
            return_type: "StackPool",
            return_note: "OS guarded virtual-memory-backed `StackPool`.",
        }],
        effects: &["Mem"],
        constraints: "Calling function MUST declare `! Mem` (otherwise checker emits `E0312`).",
        verification_restrictions: "requires_mem_effect",
        target_restrictions: &[
            "wasm32-unknown-unknown: OS guarded virtual mappings are unavailable on freestanding WebAssembly",
        ],
        trap_behavior: "traps_on_pool_exhaustion",
        referenced_type_ids: &["StackPool", "i64"],
        summary: "Creates a large OS virtual-memory-backed `StackPool` guarded by virtual pages (`! Mem`).",
        notes: &[
            "On Linux/macOS uses `mmap` with guard pages; on Windows x64 uses Win32 `VirtualAlloc` guarded mappings.",
        ],
        examples: &[BuiltinExample {
            title: "StackPool::virtual requires ! Mem (E0312)",
            kind: "standalone_check_fail",
            expected: "error",
            expected_code: Some("E0312"),
            code: "fn missing_mem() -> i64 {\n    pool p = StackPool::virtual(65536)\n    p.remaining()\n}\n",
        }],
    },
    BuiltinDescriptor {
        id: "Str::eq",
        aliases: &["eq"],
        category: "view_builtin",
        status: "supported",
        availability: "runtime_and_contract",
        call_forms: &[CallForm {
            form: "method",
            spelling: "s.eq(other)",
            receiver: Some("Str"),
        }],
        overloads: &[BuiltinOverload {
            form: "method",
            receiver: Some("Str"),
            params: &[BuiltinParam {
                name: "other",
                mode: "in",
                type_expr: "Str",
            }],
            return_type: "bool",
            return_note: "True if both strings have identical UTF-8 byte length and bytes.",
        }],
        effects: &[],
        constraints: "Both operands must be `Str`.",
        verification_restrictions: "none",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: &["Str", "bool"],
        summary: "Compares two `Str` views for exact UTF-8 byte equality.",
        notes: &["Ambiguous unqualified alias `eq` also matches `Bytes::eq`."],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "Str::from_bytes",
        aliases: &[],
        category: "view_builtin",
        status: "supported",
        availability: "runtime_only",
        call_forms: &[CallForm {
            form: "qualified",
            spelling: "Str::from_bytes(mut p, b)",
            receiver: None,
        }],
        overloads: &[BuiltinOverload {
            form: "qualified",
            receiver: None,
            params: &[
                BuiltinParam {
                    name: "p",
                    mode: "mut",
                    type_expr: "StackPool",
                },
                BuiltinParam {
                    name: "b",
                    mode: "in",
                    type_expr: "Bytes",
                },
            ],
            return_type: "Result[Str @p, Str]",
            return_note: "Validates UTF-8 and copies bytes into a `Str @p` allocated in pool `p`.",
        }],
        effects: &["Alloc(p)"],
        constraints: "First argument must be a mutable `StackPool`; validates UTF-8 before returning `Ok`.",
        verification_restrictions: "opaque_in_proofs",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: &["StackPool", "Bytes", "Result", "Str"],
        summary: "Validates UTF-8 and copies a `Bytes` view into a newly allocated `Str @p`.",
        notes: &[
            "Use `Bytes::into_str(move b)` when freezing an already owned buffer without copying.",
        ],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "Str::from_lit",
        aliases: &[],
        category: "view_builtin",
        status: "supported",
        availability: "runtime_only",
        call_forms: &[CallForm {
            form: "qualified",
            spelling: "Str::from_lit(mut p, lit)",
            receiver: None,
        }],
        overloads: &[BuiltinOverload {
            form: "qualified",
            receiver: None,
            params: &[
                BuiltinParam {
                    name: "p",
                    mode: "mut",
                    type_expr: "StackPool",
                },
                BuiltinParam {
                    name: "lit",
                    mode: "in",
                    type_expr: "Str",
                },
            ],
            return_type: "Result[Str @p, PoolFull]",
            return_note: "Copies a string literal or `Str` into pool `p` with region `@p`.",
        }],
        effects: &["Alloc(p)"],
        constraints: "First argument must be a mutable `StackPool`.",
        verification_restrictions: "opaque_in_proofs",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: &["StackPool", "Str", "Result", "PoolFull"],
        summary: "Copies a string literal or `Str` into `StackPool` `p` so its lifetime matches region `@p`.",
        notes: &[],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "Str::len",
        aliases: &["len"],
        category: "view_builtin",
        status: "supported",
        availability: "runtime_and_contract",
        call_forms: &[CallForm {
            form: "method",
            spelling: "s.len()",
            receiver: Some("Str"),
        }],
        overloads: &[BuiltinOverload {
            form: "method",
            receiver: Some("Str"),
            params: &[],
            return_type: "i64",
            return_note: "Non-negative UTF-8 byte count of `s`.",
        }],
        effects: &[],
        constraints: "Takes 0 arguments; `.len` field access is also supported.",
        verification_restrictions: "none",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: &["Str", "i64"],
        summary: "Returns the UTF-8 byte length of a `Str` view.",
        notes: &["Ambiguous unqualified alias `len` also matches `Bytes::len`."],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "TaskPool::fixed",
        aliases: &["fixed"],
        category: "pool_builtin",
        status: "supported",
        availability: "runtime_only",
        call_forms: &[CallForm {
            form: "qualified",
            spelling: "TaskPool::fixed(cap)",
            receiver: None,
        }],
        overloads: &[BuiltinOverload {
            form: "qualified",
            receiver: None,
            params: &[BuiltinParam {
                name: "cap",
                mode: "in",
                type_expr: "i64",
            }],
            return_type: "TaskPool",
            return_note: "Fixed-capacity task pool hosting stackless async frames in `async scope`.",
        }],
        effects: &[],
        constraints: "Used to construct the task pool passed to `async scope(mut tasks) |s| { ... }`.",
        verification_restrictions: "opaque_in_proofs",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: &["TaskPool", "i64"],
        summary: "Constructs a fixed-capacity `TaskPool` for structured concurrency inside `async scope`.",
        notes: &[],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "assert",
        aliases: &[],
        category: "assertion_builtin",
        status: "supported",
        availability: "runtime_only",
        call_forms: &[CallForm {
            form: "free",
            spelling: "assert(cond)",
            receiver: None,
        }],
        overloads: &[BuiltinOverload {
            form: "free",
            receiver: None,
            params: &[BuiltinParam {
                name: "cond",
                mode: "in",
                type_expr: "bool",
            }],
            return_type: "unit",
            return_note: "Returns unit when `cond` is `true`; traps with trap code 100 otherwise.",
        }],
        effects: &[],
        constraints: "Requires 1 boolean argument.",
        verification_restrictions: "runtime_check_not_proof_assumption",
        target_restrictions: &[
            "wasm32-unknown-unknown: failed assertion executes Wasm `unreachable`",
        ],
        trap_behavior: "traps_on_false",
        referenced_type_ids: &["bool", "unit"],
        summary: "Runtime assertion that traps (exit/trap code 100) if `cond` evaluates to `false`.",
        notes: &["Used in `@test`, `@sim_test`, and executable sanity checks."],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "assert_eq",
        aliases: &[],
        category: "assertion_builtin",
        status: "supported",
        availability: "runtime_only",
        call_forms: &[CallForm {
            form: "free",
            spelling: "assert_eq(lhs, rhs)",
            receiver: None,
        }],
        overloads: &[
            BuiltinOverload {
                form: "free",
                receiver: None,
                params: &[
                    BuiltinParam {
                        name: "lhs",
                        mode: "in",
                        type_expr: "Scalar | i128 | u128 | UnitEnum",
                    },
                    BuiltinParam {
                        name: "rhs",
                        mode: "in",
                        type_expr: "Scalar | i128 | u128 | UnitEnum",
                    },
                ],
                return_type: "unit",
                return_note: "Compares scalar, 128-bit integer, or unit-enum values; traps with code 100 if unequal.",
            },
            BuiltinOverload {
                form: "free",
                receiver: None,
                params: &[
                    BuiltinParam {
                        name: "lhs",
                        mode: "in",
                        type_expr: "Str | Bytes",
                    },
                    BuiltinParam {
                        name: "rhs",
                        mode: "in",
                        type_expr: "Str | Bytes",
                    },
                ],
                return_type: "unit",
                return_note: "Compares `Str` or `Bytes` views byte-for-byte; traps with code 100 if unequal.",
            },
        ],
        effects: &[],
        constraints: "Requires 2 arguments of compatible scalar, 128-bit integer, unit-enum, `Str`, or `Bytes` type.",
        verification_restrictions: "runtime_check_not_proof_assumption",
        target_restrictions: &[
            "wasm32-unknown-unknown: failed assertion executes Wasm `unreachable`",
        ],
        trap_behavior: "traps_on_false",
        referenced_type_ids: &["i64", "i128", "u128", "f64", "bool", "Str", "Bytes", "unit"],
        summary: "Runtime equality assertion supporting scalars, `i128`/`u128`, unit enums, `Str`, and `Bytes`.",
        notes: &[],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "count_ones",
        aliases: &["core::count_ones"],
        category: "bit_intrinsic",
        status: "supported",
        availability: "runtime_and_contract",
        call_forms: &[
            CallForm {
                form: "method",
                spelling: "x.count_ones()",
                receiver: Some("T: Integer"),
            },
            CallForm {
                form: "qualified",
                spelling: "core::count_ones(x)",
                receiver: None,
            },
        ],
        overloads: &[
            BuiltinOverload {
                form: "method",
                receiver: Some("T: i8|i16|i32|i64|i128|isize|u8|u16|u32|u64|u128|usize"),
                params: &[],
                return_type: "i64",
                return_note: "Population count (number of set bits) in `0..=W`, always returned as `i64`.",
            },
            BuiltinOverload {
                form: "qualified",
                receiver: None,
                params: &[BuiltinParam {
                    name: "x",
                    mode: "in",
                    type_expr: "T: i8|i16|i32|i64|i128|isize|u8|u16|u32|u64|u128|usize",
                }],
                return_type: "i64",
                return_note: "Population count (number of set bits) in `0..=W`, always returned as `i64`.",
            },
        ],
        effects: &[],
        constraints: "Operand `x` must be a fixed-width integer (`i8..i128`, `isize`, `u8..u128`, `usize`). Rejects `bool`, floats, `Str`, `Bytes`, slices, `Option`, `Result`, and `unit` (`E0216`). Narrow signed types are masked to their declared bit width `W`.",
        verification_restrictions: "none",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: ALL_INT_TYPES,
        summary: "Counts the number of 1-bits in an integer value (`0..=W`), always returning `i64`.",
        notes: &[
            "Available in both method (`x.count_ones()`) and qualified (`core::count_ones(x)`) spellings.",
            "Lowers to hardware popcount on native/Wasm targets and identical two-word popcount for `i128`/`u128`.",
        ],
        examples: &[
            BuiltinExample {
                title: "Method and core:: spellings returning i64",
                kind: "standalone_run",
                expected: "ok",
                expected_code: None,
                code: "pub fn main() -> i64 {\n    let a: u32 = 0xB4 as u32\n    let c1: i64 = a.count_ones()\n    let c2: i64 = core::count_ones(a)\n    assert_eq(c1, 4)\n    assert_eq(c2, 4)\n    let b: u128 = 0xFF as u128\n    assert_eq(b.count_ones(), 8)\n    c1 + c2\n}\n",
            },
            BuiltinExample {
                title: "Invalid non-integer operand rejected (E0216)",
                kind: "standalone_check_fail",
                expected: "error",
                expected_code: Some("E0216"),
                code: "pub fn bad_operand(flag: bool) -> i64 {\n    core::count_ones(flag)\n}\n",
            },
        ],
    },
    BuiltinDescriptor {
        id: "exists",
        aliases: &[],
        category: "verification_intrinsic",
        status: "supported",
        availability: "verification_only",
        call_forms: &[CallForm {
            form: "syntax",
            spelling: "exists i in lo..hi => pred",
            receiver: None,
        }],
        overloads: &[BuiltinOverload {
            form: "syntax",
            receiver: None,
            params: &[
                BuiltinParam {
                    name: "i",
                    mode: "in",
                    type_expr: "i64",
                },
                BuiltinParam {
                    name: "pred",
                    mode: "in",
                    type_expr: "bool",
                },
            ],
            return_type: "bool",
            return_note: "Existential quantification over integer range `lo..hi`.",
        }],
        effects: &[],
        constraints: "Valid in `req`, `ens`, `inv`, and `ghost` contracts; runtime boundary assertions require finite concrete bounds.",
        verification_restrictions: "contract_expression_only",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: &["i64", "bool"],
        summary: "Bounded existential quantifier used in specifications and contracts.",
        notes: &[
            "Unbounded quantifiers are rejected in executable `@unverified` runtime boundary checks (`V0302`).",
        ],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "forall",
        aliases: &[],
        category: "verification_intrinsic",
        status: "supported",
        availability: "verification_only",
        call_forms: &[CallForm {
            form: "syntax",
            spelling: "forall i in lo..hi => pred",
            receiver: None,
        }],
        overloads: &[BuiltinOverload {
            form: "syntax",
            receiver: None,
            params: &[
                BuiltinParam {
                    name: "i",
                    mode: "in",
                    type_expr: "i64",
                },
                BuiltinParam {
                    name: "pred",
                    mode: "in",
                    type_expr: "bool",
                },
            ],
            return_type: "bool",
            return_note: "Universal quantification over integer range `lo..hi`.",
        }],
        effects: &[],
        constraints: "Valid in `req`, `ens`, `inv`, and `ghost` contracts; runtime boundary assertions require finite concrete bounds.",
        verification_restrictions: "contract_expression_only",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: &["i64", "bool"],
        summary: "Bounded universal quantifier used in specifications, loop invariants, and postconditions.",
        notes: &[],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "layout_of",
        aliases: &[],
        category: "layout_builtin",
        status: "supported",
        availability: "runtime_and_contract",
        call_forms: &[CallForm {
            form: "free",
            spelling: "layout_of[T](n)",
            receiver: None,
        }],
        overloads: &[BuiltinOverload {
            form: "free",
            receiver: None,
            params: &[BuiltinParam {
                name: "n",
                mode: "in",
                type_expr: "i64",
            }],
            return_type: "i64",
            return_note: "Deterministic pool bytes required for a slice of `n` elements of type `T`: `align_up(size_of[T] * n, align_of[T]) + (align_of[T] - 1) + 16`.",
        }],
        effects: &[],
        constraints: "Requires one type argument `[T]` and one integer length argument `n`.",
        verification_restrictions: "none",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: &["i64", "u8", "usize"],
        summary: "Computes the exact target-aware `StackPool` byte budget for a slice of `n` elements of type `T`.",
        notes: &[
            "Includes `POOL_SLICE_OVERHEAD = 16` bytes plus worst-case alignment padding `(align_of[T] - 1)`.",
            "Shared identically between runtime checks (`if p.remaining() < layout_of[i64](xs.len)`) and formal proofs (`req p.remaining() >= layout_of[i64](xs.len)`).",
        ],
        examples: &[],
    },
    BuiltinDescriptor {
        id: "leading_zeros",
        aliases: &["core::leading_zeros"],
        category: "bit_intrinsic",
        status: "supported",
        availability: "runtime_and_contract",
        call_forms: &[
            CallForm {
                form: "method",
                spelling: "x.leading_zeros()",
                receiver: Some("T: Integer"),
            },
            CallForm {
                form: "qualified",
                spelling: "core::leading_zeros(x)",
                receiver: None,
            },
        ],
        overloads: &[
            BuiltinOverload {
                form: "method",
                receiver: Some("T: i8|i16|i32|i64|i128|isize|u8|u16|u32|u64|u128|usize"),
                params: &[],
                return_type: "i64",
                return_note: "Count of leading zero bits in `0..=W`, always returned as `i64`.",
            },
            BuiltinOverload {
                form: "qualified",
                receiver: None,
                params: &[BuiltinParam {
                    name: "x",
                    mode: "in",
                    type_expr: "T: i8|i16|i32|i64|i128|isize|u8|u16|u32|u64|u128|usize",
                }],
                return_type: "i64",
                return_note: "Count of leading zero bits in `0..=W`, always returned as `i64`.",
            },
        ],
        effects: &[],
        constraints: "Operand `x` must be a fixed-width integer; returns `W` when `x == 0`.",
        verification_restrictions: "none",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: ALL_INT_TYPES,
        summary: "Counts leading zero bits in an integer value (`0..=W`), always returning `i64`.",
        notes: &["Defined for zero input (`(0 as u32).leading_zeros() == 32`)."],
        examples: &[BuiltinExample {
            title: "Method and core:: spellings for leading_zeros",
            kind: "standalone_run",
            expected: "ok",
            expected_code: None,
            code: "pub fn main() -> i64 {\n    let x: u32 = 16 as u32\n    assert_eq(x.leading_zeros(), 27)\n    assert_eq(core::leading_zeros(x), 27)\n    assert_eq((0 as u8).leading_zeros(), 8)\n    x.leading_zeros()\n}\n",
        }],
    },
    BuiltinDescriptor {
        id: "old",
        aliases: &[],
        category: "verification_intrinsic",
        status: "supported",
        availability: "verification_only",
        call_forms: &[CallForm {
            form: "syntax",
            spelling: "old(expr)",
            receiver: None,
        }],
        overloads: &[BuiltinOverload {
            form: "syntax",
            receiver: None,
            params: &[BuiltinParam {
                name: "expr",
                mode: "in",
                type_expr: "T",
            }],
            return_type: "T",
            return_note: "Value of `expr` evaluated in the function's entry state.",
        }],
        effects: &[],
        constraints: "Verification-only postcondition construct; only valid inside `ens` clauses to relate mutated post-state to pre-state (for example `p.remaining() == old(p.remaining())`).",
        verification_restrictions: "postcondition_ens_only",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: &["i64", "StackPool"],
        summary: "Evaluates an expression in the function's entry state inside an `ens` postcondition.",
        notes: &["Has no runtime execution semantics; erased after verification."],
        examples: &[BuiltinExample {
            title: "Verification-only old() in postcondition",
            kind: "standalone_verify",
            expected: "proven",
            expected_code: None,
            code: "pub fn add_in_place(mut x: i64, d: i64) -> i64\n  req x >= 0 && x <= 100 && d >= 0 && d <= 100\n  ens ret == old(x) + d\n{\n    x = x + d\n    x\n}\n",
        }],
    },
    BuiltinDescriptor {
        id: "println",
        aliases: &[],
        category: "io_builtin",
        status: "supported",
        availability: "runtime_only",
        call_forms: &[CallForm {
            form: "free",
            spelling: "println(value)",
            receiver: None,
        }],
        overloads: &[
            BuiltinOverload {
                form: "free",
                receiver: None,
                params: &[BuiltinParam {
                    name: "value",
                    mode: "in",
                    type_expr: "Str | Bytes",
                }],
                return_type: "unit",
                return_note: "Writes bytes followed by a newline to stdout.",
            },
            BuiltinOverload {
                form: "free",
                receiver: None,
                params: &[BuiltinParam {
                    name: "value",
                    mode: "in",
                    type_expr: "i8|i16|i32|i64|i128|isize|u8|u16|u32|u64|u128|usize|bool",
                }],
                return_type: "unit",
                return_note: "Writes decimal integer (or boolean 0/1) followed by a newline to stdout.",
            },
            BuiltinOverload {
                form: "free",
                receiver: None,
                params: &[BuiltinParam {
                    name: "value",
                    mode: "in",
                    type_expr: "f32 | f64",
                }],
                return_type: "unit",
                return_note: "Writes floating-point value (widening `f32` to `f64`) followed by a newline to stdout.",
            },
        ],
        effects: &["IO"],
        constraints: "Calling function MUST declare `! IO` (checker emits `E0316` if missing); takes 1 argument.",
        verification_restrictions: "opaque_in_proofs",
        target_restrictions: &[
            "wasm32-unknown-unknown: imports host callbacks from Wasm module `trout` (`print_i64`, `print_f64`, `print_str`)",
        ],
        trap_behavior: "never",
        referenced_type_ids: &[
            "Str", "Bytes", "i64", "i128", "u128", "f32", "f64", "bool", "unit",
        ],
        summary: "Writes a formatted value and newline to standard output (`! IO`).",
        notes: &[
            "On native targets writes directly via minimal runtime console helpers without Rust formatting bloat.",
        ],
        examples: &[BuiltinExample {
            title: "println without ! IO rejected (E0316)",
            kind: "standalone_check_fail",
            expected: "error",
            expected_code: Some("E0316"),
            code: "fn pure_cannot_print() {\n    println(\"blocked\")\n}\n",
        }],
    },
    BuiltinDescriptor {
        id: "rotate_left",
        aliases: &["core::rotate_left"],
        category: "bit_intrinsic",
        status: "supported",
        availability: "runtime_and_contract",
        call_forms: &[
            CallForm {
                form: "method",
                spelling: "x.rotate_left(n)",
                receiver: Some("T: Integer"),
            },
            CallForm {
                form: "qualified",
                spelling: "core::rotate_left(x, n)",
                receiver: None,
            },
        ],
        overloads: &[
            BuiltinOverload {
                form: "method",
                receiver: Some("T: i8|i16|i32|i64|i128|isize|u8|u16|u32|u64|u128|usize"),
                params: &[BuiltinParam {
                    name: "n",
                    mode: "in",
                    type_expr: "Integer",
                }],
                return_type: "T",
                return_note: "Preserves the exact operand integer type `T`; rotates left modulo bit width `W`.",
            },
            BuiltinOverload {
                form: "qualified",
                receiver: None,
                params: &[
                    BuiltinParam {
                        name: "x",
                        mode: "in",
                        type_expr: "T: i8|i16|i32|i64|i128|isize|u8|u16|u32|u64|u128|usize",
                    },
                    BuiltinParam {
                        name: "n",
                        mode: "in",
                        type_expr: "Integer",
                    },
                ],
                return_type: "T",
                return_note: "Preserves the exact operand integer type `T`; rotates left modulo bit width `W`.",
            },
        ],
        effects: &[],
        constraints: "Operand `x` and rotation count `n` must be fixed-width integers. Method form takes 1 argument; `core::rotate_left` takes 2 arguments (wrong arity or non-integer operands emit `E0216`). Rotation count is reduced modulo bit width `W`.",
        verification_restrictions: "none",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: ALL_INT_TYPES,
        summary: "Bitwise rotates an integer value left modulo its bit width `W`, preserving operand type `T`.",
        notes: &[
            "32-bit and 64-bit rotates lower directly to native hardware rotate instructions (`rotl`/`llvm.fshl`).",
            "Available in both method (`x.rotate_left(n)`) and qualified (`core::rotate_left(x, n)`) spellings.",
        ],
        examples: &[
            BuiltinExample {
                title: "Method and core:: rotate_left preserving operand type",
                kind: "standalone_run",
                expected: "ok",
                expected_code: None,
                code: "pub fn main() -> i64 {\n    let x: u32 = 0x12345678 as u32\n    let r1: u32 = x.rotate_left(8)\n    let r2: u32 = core::rotate_left(x, 8)\n    assert_eq(r1, 0x34567812 as u32)\n    assert_eq(r2, r1)\n    r1 as i64\n}\n",
            },
            BuiltinExample {
                title: "Wrong arity on core::rotate_left rejected (E0216)",
                kind: "standalone_check_fail",
                expected: "error",
                expected_code: Some("E0216"),
                code: "pub fn bad_arity(x: u32) -> u32 {\n    core::rotate_left(x)\n}\n",
            },
            BuiltinExample {
                title: "Non-integer operand on rotate_left rejected (E0216)",
                kind: "standalone_check_fail",
                expected: "error",
                expected_code: Some("E0216"),
                code: "pub fn bad_type(x: f64) -> f64 {\n    core::rotate_left(x, 3)\n}\n",
            },
        ],
    },
    BuiltinDescriptor {
        id: "rotate_right",
        aliases: &["core::rotate_right"],
        category: "bit_intrinsic",
        status: "supported",
        availability: "runtime_and_contract",
        call_forms: &[
            CallForm {
                form: "method",
                spelling: "x.rotate_right(n)",
                receiver: Some("T: Integer"),
            },
            CallForm {
                form: "qualified",
                spelling: "core::rotate_right(x, n)",
                receiver: None,
            },
        ],
        overloads: &[
            BuiltinOverload {
                form: "method",
                receiver: Some("T: i8|i16|i32|i64|i128|isize|u8|u16|u32|u64|u128|usize"),
                params: &[BuiltinParam {
                    name: "n",
                    mode: "in",
                    type_expr: "Integer",
                }],
                return_type: "T",
                return_note: "Preserves the exact operand integer type `T`; rotates right modulo bit width `W`.",
            },
            BuiltinOverload {
                form: "qualified",
                receiver: None,
                params: &[
                    BuiltinParam {
                        name: "x",
                        mode: "in",
                        type_expr: "T: i8|i16|i32|i64|i128|isize|u8|u16|u32|u64|u128|usize",
                    },
                    BuiltinParam {
                        name: "n",
                        mode: "in",
                        type_expr: "Integer",
                    },
                ],
                return_type: "T",
                return_note: "Preserves the exact operand integer type `T`; rotates right modulo bit width `W`.",
            },
        ],
        effects: &[],
        constraints: "Operand `x` and rotation count `n` must be fixed-width integers. Rotation count is reduced modulo bit width `W`.",
        verification_restrictions: "none",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: ALL_INT_TYPES,
        summary: "Bitwise rotates an integer value right modulo its bit width `W`, preserving operand type `T`.",
        notes: &[
            "Lowers directly to native hardware rotate instructions (`rotr`/`llvm.fshr`) for 32-bit and 64-bit operands.",
        ],
        examples: &[BuiltinExample {
            title: "Method and core:: rotate_right preserving operand type",
            kind: "standalone_run",
            expected: "ok",
            expected_code: None,
            code: "pub fn main() -> i64 {\n    let x: u32 = 0x12345678 as u32\n    let r1: u32 = x.rotate_right(8)\n    let r2: u32 = core::rotate_right(x, 8)\n    assert_eq(r1, 0x78123456 as u32)\n    assert_eq(r2, r1)\n    r1 as i64\n}\n",
        }],
    },
    BuiltinDescriptor {
        id: "swap_bytes",
        aliases: &["core::swap_bytes"],
        category: "bit_intrinsic",
        status: "supported",
        availability: "runtime_and_contract",
        call_forms: &[
            CallForm {
                form: "method",
                spelling: "x.swap_bytes()",
                receiver: Some("T: Integer"),
            },
            CallForm {
                form: "qualified",
                spelling: "core::swap_bytes(x)",
                receiver: None,
            },
        ],
        overloads: &[
            BuiltinOverload {
                form: "method",
                receiver: Some("T: i8|i16|i32|i64|i128|isize|u8|u16|u32|u64|u128|usize"),
                params: &[],
                return_type: "T",
                return_note: "Reverses byte order, preserving operand integer type `T` (identity on 8-bit types).",
            },
            BuiltinOverload {
                form: "qualified",
                receiver: None,
                params: &[BuiltinParam {
                    name: "x",
                    mode: "in",
                    type_expr: "T: i8|i16|i32|i64|i128|isize|u8|u16|u32|u64|u128|usize",
                }],
                return_type: "T",
                return_note: "Reverses byte order, preserving operand integer type `T` (identity on 8-bit types).",
            },
        ],
        effects: &[],
        constraints: "Operand `x` must be a fixed-width integer; identity on `i8` and `u8`.",
        verification_restrictions: "none",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: ALL_INT_TYPES,
        summary: "Reverses the byte order of an integer value, preserving operand type `T`.",
        notes: &[],
        examples: &[BuiltinExample {
            title: "Method and core:: swap_bytes preserving operand type",
            kind: "standalone_run",
            expected: "ok",
            expected_code: None,
            code: "pub fn main() -> i64 {\n    let x: u32 = 0x12345678 as u32\n    let s1: u32 = x.swap_bytes()\n    let s2: u32 = core::swap_bytes(x)\n    assert_eq(s1, 0x78563412 as u32)\n    assert_eq(s2, s1)\n    assert_eq((0xAB as u8).swap_bytes(), 0xAB as u8)\n    s1 as i64\n}\n",
        }],
    },
    BuiltinDescriptor {
        id: "trailing_zeros",
        aliases: &["core::trailing_zeros"],
        category: "bit_intrinsic",
        status: "supported",
        availability: "runtime_and_contract",
        call_forms: &[
            CallForm {
                form: "method",
                spelling: "x.trailing_zeros()",
                receiver: Some("T: Integer"),
            },
            CallForm {
                form: "qualified",
                spelling: "core::trailing_zeros(x)",
                receiver: None,
            },
        ],
        overloads: &[
            BuiltinOverload {
                form: "method",
                receiver: Some("T: i8|i16|i32|i64|i128|isize|u8|u16|u32|u64|u128|usize"),
                params: &[],
                return_type: "i64",
                return_note: "Count of trailing zero bits in `0..=W`, always returned as `i64`.",
            },
            BuiltinOverload {
                form: "qualified",
                receiver: None,
                params: &[BuiltinParam {
                    name: "x",
                    mode: "in",
                    type_expr: "T: i8|i16|i32|i64|i128|isize|u8|u16|u32|u64|u128|usize",
                }],
                return_type: "i64",
                return_note: "Count of trailing zero bits in `0..=W`, always returned as `i64`.",
            },
        ],
        effects: &[],
        constraints: "Operand `x` must be a fixed-width integer; returns `W` when `x == 0`.",
        verification_restrictions: "none",
        target_restrictions: &[],
        trap_behavior: "never",
        referenced_type_ids: ALL_INT_TYPES,
        summary: "Counts trailing zero bits in an integer value (`0..=W`), always returning `i64`.",
        notes: &["Defined for zero input (`(0 as u32).trailing_zeros() == 32`)."],
        examples: &[BuiltinExample {
            title: "Method and core:: spellings for trailing_zeros",
            kind: "standalone_run",
            expected: "ok",
            expected_code: None,
            code: "pub fn main() -> i64 {\n    let x: u32 = 40 as u32\n    assert_eq(x.trailing_zeros(), 3)\n    assert_eq(core::trailing_zeros(x), 3)\n    assert_eq((0 as u32).trailing_zeros(), 32)\n    x.trailing_zeros()\n}\n",
        }],
    },
];

fn str_array_json(items: &[&str]) -> JsonVal {
    JsonVal::Array(items.iter().map(|s| JsonVal::Str((*s).into())).collect())
}

fn call_form_json(cf: &CallForm) -> JsonVal {
    let mut m = BTreeMap::new();
    m.insert("form".into(), JsonVal::Str(cf.form.into()));
    m.insert("spelling".into(), JsonVal::Str(cf.spelling.into()));
    m.insert(
        "receiver".into(),
        match cf.receiver {
            Some(r) => JsonVal::Str(r.into()),
            None => JsonVal::Null,
        },
    );
    JsonVal::Object(m)
}

fn overload_json(ov: &BuiltinOverload) -> JsonVal {
    let mut m = BTreeMap::new();
    m.insert("form".into(), JsonVal::Str(ov.form.into()));
    m.insert(
        "receiver".into(),
        match ov.receiver {
            Some(r) => JsonVal::Str(r.into()),
            None => JsonVal::Null,
        },
    );
    m.insert(
        "params".into(),
        JsonVal::Array(
            ov.params
                .iter()
                .map(|p| {
                    let mut pm = BTreeMap::new();
                    pm.insert("name".into(), JsonVal::Str(p.name.into()));
                    pm.insert("mode".into(), JsonVal::Str(p.mode.into()));
                    pm.insert("type_expr".into(), JsonVal::Str(p.type_expr.into()));
                    JsonVal::Object(pm)
                })
                .collect(),
        ),
    );
    m.insert("return_type".into(), JsonVal::Str(ov.return_type.into()));
    m.insert("return_note".into(), JsonVal::Str(ov.return_note.into()));
    JsonVal::Object(m)
}

fn example_json(ex: &BuiltinExample) -> JsonVal {
    let mut m = BTreeMap::new();
    m.insert("title".into(), JsonVal::Str(ex.title.into()));
    m.insert("kind".into(), JsonVal::Str(ex.kind.into()));
    m.insert("expected".into(), JsonVal::Str(ex.expected.into()));
    m.insert(
        "expected_code".into(),
        match ex.expected_code {
            Some(c) => JsonVal::Str(c.into()),
            None => JsonVal::Null,
        },
    );
    m.insert("code".into(), JsonVal::Str(ex.code.into()));
    JsonVal::Object(m)
}

fn builtin_json(b: &BuiltinDescriptor) -> JsonVal {
    let mut m = BTreeMap::new();
    m.insert("id".into(), JsonVal::Str(b.id.into()));
    m.insert("aliases".into(), str_array_json(b.aliases));
    m.insert("category".into(), JsonVal::Str(b.category.into()));
    m.insert("status".into(), JsonVal::Str(b.status.into()));
    m.insert("availability".into(), JsonVal::Str(b.availability.into()));
    m.insert(
        "call_forms".into(),
        JsonVal::Array(b.call_forms.iter().map(call_form_json).collect()),
    );
    m.insert(
        "overloads".into(),
        JsonVal::Array(b.overloads.iter().map(overload_json).collect()),
    );
    m.insert("effects".into(), str_array_json(b.effects));
    m.insert("constraints".into(), JsonVal::Str(b.constraints.into()));
    m.insert(
        "verification_restrictions".into(),
        JsonVal::Str(b.verification_restrictions.into()),
    );
    m.insert(
        "target_restrictions".into(),
        str_array_json(b.target_restrictions),
    );
    m.insert("trap_behavior".into(), JsonVal::Str(b.trap_behavior.into()));
    m.insert(
        "referenced_type_ids".into(),
        str_array_json(b.referenced_type_ids),
    );
    m.insert("summary".into(), JsonVal::Str(b.summary.into()));
    m.insert("notes".into(), str_array_json(b.notes));
    m.insert(
        "examples".into(),
        JsonVal::Array(b.examples.iter().map(example_json).collect()),
    );
    JsonVal::Object(m)
}

fn exclusion_json(e: &ExcludedInternalCategory) -> JsonVal {
    let mut m = BTreeMap::new();
    m.insert("category".into(), JsonVal::Str(e.category.into()));
    m.insert("scope".into(), JsonVal::Str(e.scope.into()));
    m.insert("reason".into(), JsonVal::Str(e.reason.into()));
    m.insert(
        "public_alternative".into(),
        JsonVal::Str(e.public_alternative.into()),
    );
    JsonVal::Object(m)
}

fn format_effects(effects: &[&str]) -> String {
    if effects.is_empty() {
        "pure".into()
    } else {
        format!("! {}", effects.join(", "))
    }
}

fn render_builtins_list_text() -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "PUBLIC BUILTINS & INTRINSICS ({}):\n",
        BUILTINS.len()
    ));
    for b in BUILTINS {
        let forms: Vec<&str> = b.call_forms.iter().map(|f| f.spelling).collect();
        out.push_str(&format!(
            "  {:<26} {:<22} {:<12} {} — {}\n",
            b.id,
            b.category,
            format_effects(b.effects),
            forms.join(" | "),
            b.summary
        ));
    }
    out.push_str("\nREVIEWED INTERNAL EXCLUSIONS (not public builtins):\n");
    for ex in EXCLUDED_INTERNAL_CATEGORIES {
        out.push_str(&format!(
            "  {:<26} {} -> {}\n",
            ex.category, ex.reason, ex.public_alternative
        ));
    }
    out.push_str(
        "\nRun `trout describe builtins <id|alias>` (for example `rotate_left`, `core::rotate_left`, `old`, or `StackPool::virtual`) for full signatures and examples.\n",
    );
    out
}

fn render_builtin_item_text(b: &BuiltinDescriptor) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{} ({}, {}, {})\n",
        b.id, b.category, b.status, b.availability
    ));
    out.push_str(&format!("  summary: {}\n", b.summary));
    out.push_str(&format!("  effects: {}\n", format_effects(b.effects)));
    out.push_str(&format!("  trap_behavior: {}\n", b.trap_behavior));
    out.push_str(&format!(
        "  verification_restrictions: {}\n",
        b.verification_restrictions
    ));
    out.push_str(&format!("  constraints: {}\n", b.constraints));
    if !b.aliases.is_empty() {
        out.push_str(&format!("  aliases: {}\n", b.aliases.join(", ")));
    }
    if !b.target_restrictions.is_empty() {
        out.push_str("  target_restrictions:\n");
        for r in b.target_restrictions {
            out.push_str(&format!("    - {r}\n"));
        }
    }
    out.push_str("  call_forms:\n");
    for cf in b.call_forms {
        out.push_str(&format!("    - [{}] {}\n", cf.form, cf.spelling));
    }
    out.push_str("  overloads:\n");
    for ov in b.overloads {
        let params: Vec<String> = ov
            .params
            .iter()
            .map(|p| {
                if p.mode == "in" {
                    format!("{}: {}", p.name, p.type_expr)
                } else {
                    format!("{} {}: {}", p.mode, p.name, p.type_expr)
                }
            })
            .collect();
        let recv = ov
            .receiver
            .map(|r| format!("[self: {r}] "))
            .unwrap_or_default();
        out.push_str(&format!(
            "    - ({}) {}({}) -> {} — {}\n",
            ov.form,
            recv,
            params.join(", "),
            ov.return_type,
            ov.return_note
        ));
    }
    if !b.notes.is_empty() {
        out.push_str("  notes:\n");
        for n in b.notes {
            out.push_str(&format!("    - {n}\n"));
        }
    }
    if !b.examples.is_empty() {
        out.push_str("  examples:\n");
        for ex in b.examples {
            out.push_str(&format!(
                "    [{}] {} ({})\n",
                ex.kind, ex.title, ex.expected
            ));
            for line in ex.code.lines() {
                out.push_str(&format!("      {line}\n"));
            }
        }
    }
    out
}

fn list_builtins() -> TopicContent {
    let mut results = BTreeMap::new();
    results.insert(
        "builtins".into(),
        JsonVal::Array(BUILTINS.iter().map(builtin_json).collect()),
    );
    results.insert(
        "excluded_internal_categories".into(),
        JsonVal::Array(
            EXCLUDED_INTERNAL_CATEGORIES
                .iter()
                .map(exclusion_json)
                .collect(),
        ),
    );
    TopicContent {
        text_body: render_builtins_list_text(),
        results_json: JsonVal::Object(results),
    }
}

fn lookup_builtin(selector: &str) -> ItemLookup {
    match resolve_with_aliases(selector, BUILTINS, |b| b.id, |b| b.aliases) {
        AliasMatch::Exact(id) | AliasMatch::Alias(id) => {
            let b = BUILTINS.iter().find(|entry| entry.id == id).unwrap();
            let mut results = BTreeMap::new();
            results.insert("entry_kind".into(), JsonVal::Str("builtin".into()));
            results.insert("builtin".into(), builtin_json(b));
            ItemLookup::Found {
                canonical_id: b.id.to_owned(),
                content: TopicContent {
                    text_body: render_builtin_item_text(b),
                    results_json: JsonVal::Object(results),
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
    use std::collections::BTreeSet;
    use trout_check::{CheckOptions, VerifierPolicy};

    #[test]
    fn builtins_are_sorted_unique_reuse_d04_type_ids_and_hide_private_abi() {
        let mut seen = BTreeSet::new();
        let mut prev: Option<&str> = None;
        for b in BUILTINS {
            assert!(seen.insert(b.id), "duplicate builtin id `{}`", b.id);
            if let Some(p) = prev {
                assert!(
                    p < b.id,
                    "BUILTINS must be sorted lexicographically: `{p}` before `{}`",
                    b.id
                );
            }
            prev = Some(b.id);
            assert!(!b.call_forms.is_empty(), "{} missing call_forms", b.id);
            assert!(!b.overloads.is_empty(), "{} missing overloads", b.id);
            assert!(
                !b.referenced_type_ids.is_empty(),
                "{} missing referenced_type_ids",
                b.id
            );
            for tid in b.referenced_type_ids {
                assert!(
                    crate::describe_types::has_type_id(tid),
                    "builtin `{}` references unknown D04 type id `{tid}`",
                    b.id
                );
            }
            assert!(!b.id.contains("trout_rt_"));
            assert!(!b.id.contains("__trout_"));
        }

        // Full rendered output must never publish private ABI symbol prefixes.
        let full = list_builtins();
        let json_str = full.results_json.to_pretty_string();
        assert!(
            !json_str.contains("trout_rt_"),
            "leaked private runtime ABI name"
        );
        assert!(
            !json_str.contains("__trout_"),
            "leaked private lowering helper name"
        );
        assert!(!full.text_body.contains("trout_rt_"));
        assert!(!full.text_body.contains("__trout_"));

        // Internal runtime ops must not resolve through public lookup.
        for internal in [
            "core::fs_open",
            "core::net_connect",
            "core::hmac_sha256",
            "core::sqrt",
            "core::get",
            "trout_rt_input",
            "__trout_i128_print",
            "print_i64",
        ] {
            assert!(
                matches!(lookup_builtin(internal), ItemLookup::NotFound),
                "internal symbol `{internal}` must not resolve publicly"
            );
        }
    }

    #[test]
    fn six_bit_intrinsics_cover_both_spellings_return_types_and_ambiguity() {
        for (id, expected_ret) in [
            ("leading_zeros", "i64"),
            ("trailing_zeros", "i64"),
            ("count_ones", "i64"),
            ("swap_bytes", "T"),
            ("rotate_left", "T"),
            ("rotate_right", "T"),
        ] {
            let qualified = format!("core::{id}");
            let ItemLookup::Found {
                canonical_id: c1,
                content: m1,
            } = lookup_builtin(id)
            else {
                panic!("expected `{id}` to resolve");
            };
            let ItemLookup::Found {
                canonical_id: c2,
                content: m2,
            } = lookup_builtin(&qualified)
            else {
                panic!("expected `{qualified}` to resolve");
            };
            assert_eq!(c1, id);
            assert_eq!(c2, id);
            assert_eq!(
                m1.results_json.to_pretty_string(),
                m2.results_json.to_pretty_string()
            );
            let desc = BUILTINS.iter().find(|b| b.id == id).unwrap();
            assert!(desc.call_forms.iter().any(|f| f.form == "method"));
            assert!(desc.call_forms.iter().any(|f| f.form == "qualified"));
            for ov in desc.overloads {
                assert_eq!(ov.return_type, expected_ret, "{id} return type mismatch");
            }
        }

        // Ambiguous aliases fail deterministically with sorted candidates.
        let ItemLookup::Ambiguous {
            candidates: len_cands,
        } = lookup_builtin("len")
        else {
            panic!("expected `len` to be ambiguous");
        };
        assert_eq!(len_cands, vec!["Bytes::len", "Str::len"]);

        let ItemLookup::Ambiguous {
            candidates: eq_cands,
        } = lookup_builtin("eq")
        else {
            panic!("expected `eq` to be ambiguous");
        };
        assert_eq!(eq_cands, vec!["Bytes::eq", "Str::eq"]);

        let ItemLookup::Ambiguous {
            candidates: fixed_cands,
        } = lookup_builtin("fixed")
        else {
            panic!("expected `fixed` to be ambiguous");
        };
        assert_eq!(
            fixed_cands,
            vec![
                "ArenaPool::fixed",
                "SlicePool::fixed",
                "SlotPool::fixed",
                "StackPool::fixed",
                "TaskPool::fixed",
            ]
        );
    }

    #[test]
    fn all_builtin_examples_validate_through_checker_interpreter_and_verifier() {
        for b in BUILTINS {
            for ex in b.examples {
                let parsed = trout_syntax::parse_source(ex.code)
                    .unwrap_or_else(|e| panic!("{} / {} failed parse: {e:?}", b.id, ex.title));
                let check = trout_check::check_workspace(
                    std::slice::from_ref(&parsed),
                    &[],
                    CheckOptions::default(),
                );
                match ex.kind {
                    "standalone_run" => {
                        assert!(
                            check.diagnostics.is_empty(),
                            "{} / {} had check errors: {:?}",
                            b.id,
                            ex.title,
                            check.diagnostics
                        );
                        let prog = trout_mir::lower_to_mir(
                            "describe_builtin_example",
                            std::slice::from_ref(&parsed),
                            &BTreeMap::new(),
                        )
                        .unwrap_or_else(|e| {
                            panic!("{} / {} failed MIR lower: {e:?}", b.id, ex.title)
                        });
                        let _out =
                            trout_mir::interp::run_mir_main(&prog, 100_000).unwrap_or_else(|e| {
                                panic!("{} / {} failed MIR interp: {e:?}", b.id, ex.title)
                            });
                    }
                    "standalone_check_fail" => {
                        let expected_code = ex.expected_code.expect("expected_code required");
                        assert!(
                            check.diagnostics.iter().any(|d| d.code == expected_code),
                            "{} / {} expected {expected_code}, got {:?}",
                            b.id,
                            ex.title,
                            check.diagnostics
                        );
                    }
                    "standalone_verify" => {
                        assert!(
                            check.diagnostics.is_empty(),
                            "{} / {} check failed: {:?}",
                            b.id,
                            ex.title,
                            check.diagnostics
                        );
                        let reports = trout_verify::verify_workspace(
                            std::slice::from_ref(&parsed),
                            &[],
                            &VerifierPolicy::default(),
                        );
                        assert!(
                            !reports.is_empty() && reports.iter().all(|r| r.overall.is_proven()),
                            "{} / {} did not verify: {reports:?}",
                            b.id,
                            ex.title
                        );
                    }
                    other => panic!("unexpected example kind `{other}`"),
                }
            }
        }
    }
}
