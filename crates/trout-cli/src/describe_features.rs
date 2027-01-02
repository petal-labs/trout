//! `trout describe features [id]` — compiler features, language specs, and target restrictions.
//!
//! Strictly static and offline: enumerates recognized target layouts directly from
//! [`trout_check::TargetProfile::ALL`], derives advertised describe topics from
//! [`crate::describe_cmd::registered_topic_ids`], and never probes `PATH`, sysroots,
//! local tool installations, or project manifests.

use std::collections::BTreeMap;
use trout_check::TargetProfile;
use trout_core::JsonVal;

use crate::describe_cmd::{
    AliasMatch, ItemLookup, TopicContent, TopicHandler, TopicSummary, registered_topic_ids,
    resolve_with_aliases,
};
use crate::publish_cmd;

pub(crate) const TOPIC_HANDLER: TopicHandler = TopicHandler {
    meta: TopicSummary {
        id: "features",
        title: "Compiler Features, Spec Versions, and Target Restrictions",
        summary: "Supported and restricted language features, backends, target profiles, and advertised describe topics.",
        aliases: &["feature", "targets", "capabilities"],
    },
    list: list_features,
    lookup: lookup_feature,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LanguageSpecEntry {
    id: &'static str,
    status: &'static str,
    summary: &'static str,
}

const LANGUAGE_SPECS: &[LanguageSpecEntry] = &[
    LanguageSpecEntry {
        id: "v0.1",
        status: "frozen_baseline",
        summary: "Core value semantics, stack/typed pools, explicit effects, contracts, and Alethe proof checking.",
    },
    LanguageSpecEntry {
        id: "v0.2",
        status: "additive_supported",
        summary: "Workspace manifests, MVS/lockfiles, standard library modules, Str/Bytes views, and @sim_test replay.",
    },
    LanguageSpecEntry {
        id: "v0.3",
        status: "additive_draft",
        summary: "Async effect polymorphism, cross-OS linking, WebAssembly targets, bitwise ops/intrinsics, scoped threads, f32/i128/u128, and Tier 0-only verification.",
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TargetCapabilityDescriptor {
    pub(crate) profile: TargetProfile,
    pub(crate) backends: &'static [&'static str],
    pub(crate) object_emission: &'static str,
    pub(crate) binary_linking: &'static str,
    pub(crate) direct_execution: &'static str,
    pub(crate) sim_test: &'static str,
    pub(crate) restrictions: &'static [&'static str],
}

fn describe_target(profile: TargetProfile) -> TargetCapabilityDescriptor {
    if profile == TargetProfile::LINUX_X64 {
        TargetCapabilityDescriptor {
            profile,
            backends: &["cranelift", "llvm"],
            object_emission: "supported",
            binary_linking: "supported",
            direct_execution: "native_host_only",
            sim_test: "supported",
            restrictions: &[
                "ThinLTO (--lto=thin) requires --backend llvm.",
                "Cross-OS executable linking requires a target sysroot, libtrout_rt.a, and lld.",
                "trout run and trout test execute directly only on a matching x86_64-unknown-linux-gnu host.",
            ],
        }
    } else if profile == TargetProfile::LINUX_ARM64 {
        TargetCapabilityDescriptor {
            profile,
            backends: &["cranelift", "llvm"],
            object_emission: "supported",
            binary_linking: "supported",
            direct_execution: "native_host_only",
            sim_test: "supported",
            restrictions: &[
                "ThinLTO (--lto=thin) requires --backend llvm.",
                "Cross-OS executable linking requires a target sysroot, libtrout_rt.a, and lld.",
                "trout run and trout test execute directly only on a matching aarch64-unknown-linux-gnu host.",
            ],
        }
    } else if profile == TargetProfile::MACOS_ARM64 {
        TargetCapabilityDescriptor {
            profile,
            backends: &["cranelift", "llvm"],
            object_emission: "supported",
            binary_linking: "supported",
            direct_execution: "native_host_only",
            sim_test: "supported",
            restrictions: &[
                "ThinLTO (--lto=thin) requires --backend llvm.",
                "Cross-OS executable linking requires a macOS SDK sysroot, libtrout_rt.a, and ld64.lld.",
                "Frames >= 64 KiB request the Darwin stack probe.",
                "trout run and trout test execute directly only on a matching aarch64-apple-darwin host.",
            ],
        }
    } else if profile == TargetProfile::WINDOWS_X64 {
        TargetCapabilityDescriptor {
            profile,
            backends: &["cranelift", "llvm"],
            object_emission: "supported",
            binary_linking: "native_host_only",
            direct_execution: "native_host_only",
            sim_test: "supported",
            restrictions: &[
                "Uses LLP64 at the C ABI boundary (c_long is 4 bytes); Trout usize and i64 remain 64-bit.",
                "Windows executable linking (--bin) requires a native x86_64-pc-windows-msvc host with MSVC SDK and lld-link; omit --bin for cross-object emission.",
                "Windows ThinLTO (--lto=thin) requires --backend llvm.",
                "trout run and trout test execute directly only on a native x86_64-pc-windows-msvc host.",
            ],
        }
    } else if profile == TargetProfile::WASM32_WASIP1 {
        TargetCapabilityDescriptor {
            profile,
            backends: &["llvm"],
            object_emission: "supported",
            binary_linking: "supported",
            direct_execution: "runner_required",
            sim_test: "supported",
            restrictions: &[
                "Requires --backend llvm; Cranelift does not support WebAssembly targets.",
                "ThinLTO (--lto=thin) is rejected for WebAssembly run/test.",
                "Linking requires a WASI sysroot, WASI libtrout_rt.a, and wasm-ld.",
                "Execution requires a WASI Preview 1 runner (wasmtime, wasmer, or node via PATH or TROUT_WASM_RUNNER).",
                "No live TCP/UDP/TLS sockets, OS signals, child process spawning, or native threads.",
            ],
        }
    } else {
        debug_assert_eq!(profile, TargetProfile::WASM32_UNKNOWN);
        TargetCapabilityDescriptor {
            profile,
            backends: &["llvm"],
            object_emission: "supported",
            binary_linking: "supported",
            direct_execution: "runner_required",
            sim_test: "unsupported",
            restrictions: &[
                "Requires --backend llvm; Cranelift does not support WebAssembly targets.",
                "ThinLTO (--lto=thin) is rejected for WebAssembly run/test.",
                "Pure compute and host-print modules link without a C sysroot or runtime archive; runtime helpers require a freestanding libtrout_rt.a.",
                "@sim_test is unsupported on wasm32-unknown-unknown; use wasm32-wasip1 or a native target.",
                "Execution requires node (or TROUT_WASM_RUNNER) providing the trout host print imports.",
            ],
        }
    }
}

pub(crate) fn all_targets() -> Vec<TargetCapabilityDescriptor> {
    TargetProfile::ALL
        .into_iter()
        .map(describe_target)
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FeatureDescriptor {
    pub(crate) id: &'static str,
    pub(crate) aliases: &'static [&'static str],
    pub(crate) status: &'static str,
    pub(crate) maturity: &'static str,
    pub(crate) spec_version: &'static str,
    pub(crate) summary: &'static str,
    pub(crate) backends: &'static [&'static str],
    pub(crate) targets: &'static [&'static str],
    pub(crate) restrictions: &'static [&'static str],
    pub(crate) related_topics: &'static [&'static str],
    pub(crate) evidence: &'static str,
}

const ALL_TARGETS_SLICE: &[&str] = &[
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "aarch64-apple-darwin",
    "x86_64-pc-windows-msvc",
    "wasm32-wasip1",
    "wasm32-unknown-unknown",
];

const NATIVE_TARGETS_SLICE: &[&str] = &[
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "aarch64-apple-darwin",
    "x86_64-pc-windows-msvc",
];

const SIM_TARGETS_SLICE: &[&str] = &[
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "aarch64-apple-darwin",
    "x86_64-pc-windows-msvc",
    "wasm32-wasip1",
];

const WASM_TARGETS_SLICE: &[&str] = &["wasm32-wasip1", "wasm32-unknown-unknown"];

pub(crate) const FEATURES: &[FeatureDescriptor] = &[
    FeatureDescriptor {
        id: "backends",
        aliases: &["codegen", "cranelift", "llvm"],
        status: "supported",
        maturity: "stable",
        spec_version: "v0.3",
        summary: "Cranelift fast native dev backend and LLVM optimized native (-O3, ThinLTO) and WebAssembly backend.",
        backends: &["cranelift", "llvm"],
        targets: ALL_TARGETS_SLICE,
        restrictions: &[
            "Cranelift supports native targets only and rejects WebAssembly targets.",
            "ThinLTO (--lto=thin) requires native LLVM and is rejected with --backend cranelift or WebAssembly run/test.",
        ],
        related_topics: &["features"],
        evidence: "crates/trout-cli/src/main.rs, crates/trout-cranelift, crates/trout-llvm",
    },
    FeatureDescriptor {
        id: "contracts",
        aliases: &["spec", "specs", "req", "ens"],
        status: "supported",
        maturity: "stable",
        spec_version: "v0.1",
        summary: "Executable and specification contracts (spec/impl, req, ens, inv, dec, old, ghost fn) plus transitive trout spec lock baselines.",
        backends: &["cranelift", "llvm"],
        targets: ALL_TARGETS_SLICE,
        restrictions: &[
            "Ghost functions are specification-only and cannot be called from runtime code.",
        ],
        related_topics: &["features", "syntax", "diagnostics"],
        evidence: "docs/spec-v0.1.md, examples/prefix_sums, ci/spec-baseline.sh",
    },
    FeatureDescriptor {
        id: "cross-linking",
        aliases: &["cross-compile", "sysroot"],
        status: "restricted",
        maturity: "beta",
        spec_version: "v0.3",
        summary: "Cross-target object emission and lld-backed standalone executable linking using managed sysroots (trout setup sysroot).",
        backends: &["cranelift", "llvm"],
        targets: ALL_TARGETS_SLICE,
        restrictions: &[
            "x86_64-pc-windows-msvc executable linking (--bin) requires a native Windows x64 MSVC host; omit --bin for cross-object emission.",
            "Cross-compiled native executables cannot be executed directly via trout run or trout test on a foreign host.",
            "Local sysroot and linker availability are inspected by trout doctor, not trout describe.",
        ],
        related_topics: &["features"],
        evidence: "docs/spec-v0.3.md §2, crates/trout-cli/src/native.rs, crates/trout-check/src/target.rs",
    },
    FeatureDescriptor {
        id: "deterministic-simulation",
        aliases: &["sim", "dst", "sim_test"],
        status: "supported",
        maturity: "stable",
        spec_version: "v0.2",
        summary: "Seeded virtual-time deterministic simulation (@sim_test) with double-run bit-identical trace verification for clock, net, fs, and rand.",
        backends: &["cranelift", "llvm"],
        targets: SIM_TARGETS_SLICE,
        restrictions: &[
            "Unsupported on wasm32-unknown-unknown; use a native target or wasm32-wasip1.",
            "Live TLS, OS process spawn, OS signals, and crypto::secure_fill report Unsupported/Unavailable inside simulation.",
        ],
        related_topics: &["features", "diagnostics"],
        evidence: "docs/spec-v0.3.md §3, crates/trout-runtime/src/scheduler.rs, crates/trout-cli/src/main.rs",
    },
    FeatureDescriptor {
        id: "effect-polymorphism",
        aliases: &["effect-poly"],
        status: "supported",
        maturity: "stable",
        spec_version: "v0.3",
        summary: "Higher-order effect variables ([!E], [!E: Sync], [!E: Async]) supporting pure, synchronous, and suspending callbacks.",
        backends: &["cranelift", "llvm"],
        targets: ALL_TARGETS_SLICE,
        restrictions: &[
            "Instantiating [!E: Sync] with Async or combining contradictory Sync + Async bounds is rejected with E0313.",
            "Passing a suspending callback to a synchronous callback parameter is rejected with E0316.",
        ],
        related_topics: &["features", "syntax", "diagnostics"],
        evidence: "docs/spec-v0.3.md §1, crates/trout-cli/tests/phase18_async_poly_cross_link.rs",
    },
    FeatureDescriptor {
        id: "effects",
        aliases: &["effect-system"],
        status: "supported",
        maturity: "stable",
        spec_version: "v0.1",
        summary: "Pure-by-default function signatures with explicit ! Alloc(p), IO, Env, FS, Net, Process, Clock, Rand, Mem, Async, Thread, and FFI effects.",
        backends: &["cranelift", "llvm"],
        targets: ALL_TARGETS_SLICE,
        restrictions: &[
            "Dependencies default to pure + Alloc only; ambient effects require explicit root trout.toml grants and never widen transitively.",
            "Process effect requires an explicit root [capabilities] grant even for the entry package.",
        ],
        related_topics: &["features", "diagnostics", "builtins"],
        evidence: "docs/spec-v0.1.md, docs/spec-v0.3.md §3, crates/trout-check/src/system_effects.rs",
    },
    FeatureDescriptor {
        id: "ffi",
        aliases: &["extern-c", "c-interop"],
        status: "restricted",
        maturity: "stable",
        spec_version: "v0.3",
        summary: "Quarantined C foreign function interface (trusted extern \"C\") gated by explicit ! FFI effect and root [trust] policy.",
        backends: &["cranelift", "llvm"],
        targets: NATIVE_TARGETS_SLICE,
        restrictions: &[
            "Requires explicit root [trust] authorization; package signatures never grant FFI privileges.",
            "Every trusted extern is a trust root: callers must be @unverified (V0301 under --strict), and trust-audit lists reverse_caller chains.",
            "Extern signatures and guards are hashed into the spec lock; extern effects propagate to callers and `FFI` is rejected in const/contract expressions.",
            "Extern req/ens guards are runtime-checked (traps 101/102) and limited to parameters, `ret`, consts and ghost names; old(..) and quantifiers are rejected.",
        ],
        related_topics: &["features", "syntax", "diagnostics"],
        evidence: "docs/spec-v0.3.md, crates/trout-check/tests/extern_abi.rs, crates/trout-cli/tests/ffi_scalar_abi.rs",
    },
    FeatureDescriptor {
        id: "generics",
        aliases: &["parametric-polymorphism"],
        status: "supported",
        maturity: "stable",
        spec_version: "v0.1",
        summary: "Monomorphized generic functions, structs, enums, specs, and impl blocks.",
        backends: &["cranelift", "llvm"],
        targets: ALL_TARGETS_SLICE,
        restrictions: &[
            "Generic items are monomorphized at compile time; dynamic dispatch uses explicit spec object forms where supported.",
        ],
        related_topics: &["features", "syntax", "types"],
        evidence: "crates/trout-cli/tests/generic_impl.rs, crates/trout-check",
    },
    FeatureDescriptor {
        id: "multithreaded-async-executor",
        aliases: &["mt-executor", "work-stealing"],
        status: "unsupported",
        maturity: "planned",
        spec_version: "none",
        summary: "Opt-in persistent multithreaded async executor for eligible tasks (planned in issue #234, not implemented).",
        backends: &[],
        targets: &[],
        restrictions: &[
            "Not implemented in this compiler version; async tasks run cooperatively on an explicit TaskPool.",
            "For parallel synchronous CPU work on native hosts, use std::thread::scope (feature `scoped-threads`).",
        ],
        related_topics: &["features"],
        evidence: "benchmarks/README.md (pending #234), crates/trout-runtime/src/scheduler.rs",
    },
    FeatureDescriptor {
        id: "numeric-primitives",
        aliases: &["numerics", "bitwise", "i128", "f32"],
        status: "supported",
        maturity: "stable",
        spec_version: "v0.3",
        summary: "Fixed-width signed/unsigned integers (i8..i128, u8..u128, usize), IEEE-754 f32/f64, checked/wrapping/saturating arithmetic, bitwise ops, and 6 bit intrinsics.",
        backends: &["cranelift", "llvm"],
        targets: ALL_TARGETS_SLICE,
        restrictions: &[
            "128-bit integer arithmetic lowers to target-independent two-word helpers with zero compiler-rt libcalls.",
            "See the `types` topic for exact fixed layouts, integer bounds, and platform vs Trout word widths.",
        ],
        related_topics: &["features", "syntax", "types", "builtins"],
        evidence: "docs/spec-v0.3.md §4 & §7, crates/trout-mir/src/lower/numeric.rs",
    },
    FeatureDescriptor {
        id: "pools",
        aliases: &["regions", "memory-pools", "stack-pool"],
        status: "supported",
        maturity: "stable",
        spec_version: "v0.1",
        summary: "Explicit region-scoped memory pools (@stack StackPool, ArenaPool, SlicePool, SlotPool) with O(1) rollback and disjoint try_split subpools.",
        backends: &["cranelift", "llvm"],
        targets: ALL_TARGETS_SLICE,
        restrictions: &[
            "Every @stack slice/Str/Bytes allocation incurs POOL_SLICE_OVERHEAD = 16 bytes plus alignment padding.",
            "OS virtual memory reservation (StackPool::virtual, try_reserve) requires ! Mem.",
            "Concurrent sibling tasks cannot share one mutable @stack pool without try_split (E0305).",
        ],
        related_topics: &["features", "types", "diagnostics"],
        evidence: "docs/spec-v0.1.md §4, crates/trout-runtime/src/pool.rs",
    },
    FeatureDescriptor {
        id: "scoped-threads",
        aliases: &["threads", "std-thread"],
        status: "restricted",
        maturity: "beta",
        spec_version: "v0.3",
        summary: "Structured two-worker synchronous scopes (std::thread::scope, scope_into) and pool-owned atomics, mutex, rwlock, semaphore, and barrier (! Thread).",
        backends: &["cranelift", "llvm"],
        targets: NATIVE_TARGETS_SLICE,
        restrictions: &[
            "Worker inputs and results must be flat copyable values (no pools, views, slices, channels, dyn interfaces, or linear handles).",
            "Workers cannot implicitly capture outer variables, suspend (! Async), or perform ambient host effects.",
            "Nested worker scopes return ThreadError::Deadlock.",
            "On wasm32-wasip1 and wasm32-unknown-unknown, thread::supported() is false and operations return Unsupported.",
        ],
        related_topics: &["features", "effects"],
        evidence: "docs/spec-v0.3.md §5, crates/trout-runtime/src/threads.rs",
    },
    FeatureDescriptor {
        id: "structured-concurrency",
        aliases: &["async", "async-scope", "task-group"],
        status: "supported",
        maturity: "stable",
        spec_version: "v0.3",
        summary: "Stackless FutureFrame async functions, explicit TaskPool, async scope(mut tasks), try_join/race, bounded TaskGroup, and channels.",
        backends: &["cranelift", "llvm"],
        targets: ALL_TARGETS_SLICE,
        restrictions: &[
            "No hidden global executor or detached fire-and-forget tasks; every spawned task finishes or cancels before scope exit.",
            "Uses a single-threaded cooperative scheduler per TaskPool (persistent multithreaded executor is unsupported).",
        ],
        related_topics: &["features", "syntax", "types", "diagnostics"],
        evidence: "docs/spec-v0.3.md §1, std/task.tr, crates/trout-cli/tests/dynamic_task_group_231.rs",
    },
    FeatureDescriptor {
        id: "tailrec",
        aliases: &["tail-recursion", "tco"],
        status: "unsupported",
        maturity: "planned",
        spec_version: "none",
        summary: "Guaranteed bounded-stack direct self-tail recursion via @tailrec (planned in issue #228, not implemented).",
        backends: &[],
        targets: &[],
        restrictions: &[
            "Not implemented in this compiler version; use explicit loops with inv/dec contracts for guaranteed O(1) stack.",
        ],
        related_topics: &["features"],
        evidence: "GitHub issue #228 (not yet implemented in parser/MIR)",
    },
    FeatureDescriptor {
        id: "tooling",
        aliases: &["cli", "lsp", "mcp"],
        status: "supported",
        maturity: "stable",
        spec_version: "v0.3",
        summary: "Single-binary toolchain with fmt, check, verify, build, run, test, sim, bench, doc, doctor, guide, describe, spec lock, query, publish, registry, lsp, and mcp.",
        backends: &["cranelift", "llvm"],
        targets: ALL_TARGETS_SLICE,
        restrictions: &[
            "Local toolchain probes (clang, lld, sysroots, Wasm runners) live in `trout doctor`, not `trout describe`.",
        ],
        related_topics: &["features"],
        evidence: "crates/trout-cli/src/main.rs, crates/trout-lsp",
    },
    FeatureDescriptor {
        id: "verification",
        aliases: &["verifier", "proofs", "alethe"],
        status: "supported",
        maturity: "stable",
        spec_version: "v0.3",
        summary: "Built-in Tier 0 formal verifier checked locally by zero-dependency trout-kernel with 3-valued verdicts (proven, refuted, unknown) and MIR/LIR counterexample validation.",
        backends: &["cranelift", "llvm"],
        targets: ALL_TARGETS_SLICE,
        restrictions: &[
            "Tier 1 (external cvc5) was removed in v0.3; verification is Tier 0 built-in only.",
            "Dependency proofs/ folders are ignored; local verification is always authoritative and unknown/refuted verdicts are never downgraded.",
        ],
        related_topics: &["features", "diagnostics"],
        evidence: "docs/spec-v0.3.md, crates/trout-verify, crates/trout-kernel",
    },
    FeatureDescriptor {
        id: "webassembly",
        aliases: &["wasm", "wasi"],
        status: "restricted",
        maturity: "beta",
        spec_version: "v0.3",
        summary: "LLVM-based WebAssembly compilation for WASI Preview 1 commands (wasm32-wasip1) and freestanding host-callable modules (wasm32-unknown-unknown).",
        backends: &["llvm"],
        targets: WASM_TARGETS_SLICE,
        restrictions: &[
            "Requires LLVM backend; Cranelift rejects WebAssembly targets.",
            "Linear-memory pointers are 32-bit (p:32:32), while Trout usize and i64 remain 64-bit and MIR aggregate slots are 8 bytes.",
            "No live TCP/UDP/TLS sockets, OS signals, child process spawning, or native threads.",
            "@sim_test is supported on wasm32-wasip1 and unsupported on wasm32-unknown-unknown.",
        ],
        related_topics: &["features", "types"],
        evidence: "docs/spec-v0.3.md §3, crates/trout-cli/src/wasm_run.rs, crates/trout-check/src/target.rs",
    },
];

fn str_array_json(items: &[&str]) -> JsonVal {
    JsonVal::Array(
        items
            .iter()
            .map(|s| JsonVal::Str((*s).to_string()))
            .collect(),
    )
}

fn active_related_topics(declared: &[&str]) -> Vec<&'static str> {
    let active = registered_topic_ids();
    let mut out: Vec<&'static str> = active
        .into_iter()
        .filter(|id| declared.contains(id))
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

fn compiler_identity_json() -> JsonVal {
    let mut obj = BTreeMap::new();
    obj.insert(
        "kernel_version".into(),
        JsonVal::Str(trout_kernel::KERNEL_VERSION.into()),
    );
    obj.insert(
        "toolchain".into(),
        JsonVal::Str(publish_cmd::toolchain_string()),
    );
    obj.insert(
        "version".into(),
        JsonVal::Str(env!("CARGO_PKG_VERSION").into()),
    );
    JsonVal::Object(obj)
}

fn language_specs_json() -> JsonVal {
    JsonVal::Array(
        LANGUAGE_SPECS
            .iter()
            .map(|s| {
                let mut obj = BTreeMap::new();
                obj.insert("id".into(), JsonVal::Str(s.id.into()));
                obj.insert("status".into(), JsonVal::Str(s.status.into()));
                obj.insert("summary".into(), JsonVal::Str(s.summary.into()));
                JsonVal::Object(obj)
            })
            .collect(),
    )
}

fn target_to_json(t: &TargetCapabilityDescriptor) -> JsonVal {
    let mut obj = BTreeMap::new();
    obj.insert(
        "arithmetic".into(),
        JsonVal::Str(t.profile.arithmetic.into()),
    );
    obj.insert("backends".into(), str_array_json(t.backends));
    obj.insert(
        "binary_linking".into(),
        JsonVal::Str(t.binary_linking.into()),
    );
    obj.insert(
        "c_long_bytes".into(),
        JsonVal::Int(i128::from(t.profile.c_long.size)),
    );
    obj.insert(
        "direct_execution".into(),
        JsonVal::Str(t.direct_execution.into()),
    );
    obj.insert(
        "executable_extension".into(),
        JsonVal::Str(t.profile.executable_extension.into()),
    );
    obj.insert(
        "object_emission".into(),
        JsonVal::Str(t.object_emission.into()),
    );
    obj.insert(
        "object_extension".into(),
        JsonVal::Str(t.profile.object_extension.into()),
    );
    obj.insert(
        "pointer_bytes".into(),
        JsonVal::Int(i128::from(t.profile.pointer.size)),
    );
    obj.insert("restrictions".into(), str_array_json(t.restrictions));
    obj.insert("sim_test".into(), JsonVal::Str(t.sim_test.into()));
    obj.insert(
        "stack_align".into(),
        JsonVal::Int(i128::from(t.profile.stack_align)),
    );
    obj.insert("triple".into(), JsonVal::Str(t.profile.triple.into()));
    JsonVal::Object(obj)
}

fn feature_to_json(f: &FeatureDescriptor) -> JsonVal {
    let mut aliases: Vec<&str> = f.aliases.to_vec();
    aliases.sort_unstable();
    aliases.dedup();
    let related = active_related_topics(f.related_topics);

    let mut obj = BTreeMap::new();
    obj.insert("aliases".into(), str_array_json(&aliases));
    obj.insert("backends".into(), str_array_json(f.backends));
    obj.insert("evidence".into(), JsonVal::Str(f.evidence.into()));
    obj.insert("id".into(), JsonVal::Str(f.id.into()));
    obj.insert("maturity".into(), JsonVal::Str(f.maturity.into()));
    obj.insert("related_topics".into(), str_array_json(&related));
    obj.insert("restrictions".into(), str_array_json(f.restrictions));
    obj.insert("spec_version".into(), JsonVal::Str(f.spec_version.into()));
    obj.insert("status".into(), JsonVal::Str(f.status.into()));
    obj.insert("summary".into(), JsonVal::Str(f.summary.into()));
    obj.insert("targets".into(), str_array_json(f.targets));
    JsonVal::Object(obj)
}

fn render_features_list_text(
    targets: &[TargetCapabilityDescriptor],
    advertised: &[&str],
) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Compiler: {} (version {}, kernel {})\n",
        publish_cmd::toolchain_string(),
        env!("CARGO_PKG_VERSION"),
        trout_kernel::KERNEL_VERSION
    ));
    out.push_str("Language specs: ");
    out.push_str(
        &LANGUAGE_SPECS
            .iter()
            .map(|s| format!("{} ({})", s.id, s.status))
            .collect::<Vec<_>>()
            .join(", "),
    );
    out.push('\n');
    out.push_str(&format!("Describe topics: {}\n\n", advertised.join(", ")));

    out.push_str("FEATURES:\n");
    for f in FEATURES {
        out.push_str(&format!(
            "  {:<28} [{:<11} / {:<7} / {:<4}] {}\n",
            f.id, f.status, f.maturity, f.spec_version, f.summary
        ));
    }

    out.push_str("\nTARGETS:\n");
    for t in targets {
        out.push_str(&format!(
            "  {:<26} backends=[{}] link={} exec={} sim={}\n",
            t.profile.triple,
            t.backends.join(","),
            t.binary_linking,
            t.direct_execution,
            t.sim_test
        ));
    }
    out.push_str(
        "\nRun `trout describe features <id|triple>` for details, or `trout doctor` for local tool/sysroot probes.\n",
    );
    out
}

fn render_feature_item_text(f: &FeatureDescriptor) -> String {
    let related = active_related_topics(f.related_topics);
    let mut out = String::new();
    out.push_str(&format!("Feature: {}\n", f.id));
    out.push_str(&format!(
        "Status: {} (maturity: {}, spec: {})\n",
        f.status, f.maturity, f.spec_version
    ));
    if !f.aliases.is_empty() {
        out.push_str(&format!("Aliases: {}\n", f.aliases.join(", ")));
    }
    out.push_str(&format!("Summary: {}\n", f.summary));
    out.push_str(&format!(
        "Backends: {}\n",
        if f.backends.is_empty() {
            "(none)".to_string()
        } else {
            f.backends.join(", ")
        }
    ));
    out.push_str(&format!(
        "Targets: {}\n",
        if f.targets.is_empty() {
            "(none)".to_string()
        } else {
            f.targets.join(", ")
        }
    ));
    if !f.restrictions.is_empty() {
        out.push_str("Restrictions:\n");
        for r in f.restrictions {
            out.push_str(&format!("  - {r}\n"));
        }
    }
    if !related.is_empty() {
        out.push_str(&format!("Related topics: {}\n", related.join(", ")));
    }
    out.push_str(&format!("Evidence: {}\n", f.evidence));
    out
}

fn render_target_item_text(t: &TargetCapabilityDescriptor) -> String {
    let mut out = String::new();
    out.push_str(&format!("Target: {}\n", t.profile.triple));
    out.push_str(&format!(
        "Layout: pointer={}B, c_long={}B, stack_align={}B, arithmetic={}\n",
        t.profile.pointer.size, t.profile.c_long.size, t.profile.stack_align, t.profile.arithmetic
    ));
    out.push_str(&format!("Backends: {}\n", t.backends.join(", ")));
    out.push_str(&format!(
        "Support: object_emission={}, binary_linking={}, direct_execution={}, sim_test={}\n",
        t.object_emission, t.binary_linking, t.direct_execution, t.sim_test
    ));
    out.push_str("Restrictions:\n");
    for r in t.restrictions {
        out.push_str(&format!("  - {r}\n"));
    }
    out
}

fn list_features() -> TopicContent {
    let targets = all_targets();
    let advertised = registered_topic_ids();

    let mut results = BTreeMap::new();
    results.insert("advertised_topics".into(), str_array_json(&advertised));
    results.insert("compiler".into(), compiler_identity_json());
    results.insert(
        "features".into(),
        JsonVal::Array(FEATURES.iter().map(feature_to_json).collect()),
    );
    results.insert("language_specs".into(), language_specs_json());
    results.insert(
        "targets".into(),
        JsonVal::Array(targets.iter().map(target_to_json).collect()),
    );

    TopicContent {
        results_json: JsonVal::Object(results),
        text_body: render_features_list_text(&targets, &advertised),
    }
}

fn lookup_feature(selector: &str) -> ItemLookup {
    // 1. Resolve against audited feature IDs and explicit aliases.
    match resolve_with_aliases(selector, FEATURES, |f| f.id, |f| f.aliases) {
        AliasMatch::Exact(id) | AliasMatch::Alias(id) => {
            let feature = FEATURES
                .iter()
                .find(|f| f.id == id)
                .expect("resolved feature ID must exist");
            let mut results = BTreeMap::new();
            results.insert("entry_kind".into(), JsonVal::Str("feature".into()));
            results.insert("feature".into(), feature_to_json(feature));
            return ItemLookup::Found {
                canonical_id: feature.id.to_string(),
                content: TopicContent {
                    results_json: JsonVal::Object(results),
                    text_body: render_feature_item_text(feature),
                },
            };
        }
        AliasMatch::Ambiguous(candidates) => {
            return ItemLookup::Ambiguous { candidates };
        }
        AliasMatch::NotFound => {}
    }

    // 2. Also allow direct lookup by recognized target triple via `TargetProfile::for_triple`.
    if let Ok(profile) = TargetProfile::for_triple(selector) {
        let target = describe_target(profile);
        let mut results = BTreeMap::new();
        results.insert("entry_kind".into(), JsonVal::Str("target".into()));
        results.insert("target".into(), target_to_json(&target));
        return ItemLookup::Found {
            canonical_id: target.profile.triple.to_string(),
            content: TopicContent {
                results_json: JsonVal::Object(results),
                text_body: render_target_item_text(&target),
            },
        };
    }

    ItemLookup::NotFound
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn all_recognized_target_profiles_round_trip_and_match_restrictions() {
        let targets = all_targets();
        assert_eq!(targets.len(), TargetProfile::ALL.len());

        let mut seen = BTreeSet::new();
        for t in &targets {
            assert!(
                seen.insert(t.profile.triple),
                "duplicate triple {}",
                t.profile.triple
            );
            assert_eq!(TargetProfile::for_triple(t.profile.triple), Ok(t.profile));
            assert!(!t.restrictions.is_empty());
        }

        // Cross-check Windows MSVC, freestanding Wasm, WASI, and native Linux/macOS rules.
        let win = describe_target(TargetProfile::WINDOWS_X64);
        assert_eq!(win.profile.c_long.size, 4);
        assert_eq!(win.binary_linking, "native_host_only");
        assert_eq!(win.direct_execution, "native_host_only");

        let wasi = describe_target(TargetProfile::WASM32_WASIP1);
        assert_eq!(wasi.backends, &["llvm"]);
        assert_eq!(wasi.profile.pointer.size, 4);
        assert_eq!(wasi.sim_test, "supported");
        assert_eq!(wasi.direct_execution, "runner_required");

        let freestanding = describe_target(TargetProfile::WASM32_UNKNOWN);
        assert_eq!(freestanding.backends, &["llvm"]);
        assert_eq!(freestanding.sim_test, "unsupported");
        assert_eq!(freestanding.direct_execution, "runner_required");

        // Unsupported target triple fails via TargetProfile::for_triple and lookup_feature.
        assert!(TargetProfile::for_triple("riscv64-unknown-none").is_err());
        assert_eq!(lookup_feature("riscv64-unknown-none"), ItemLookup::NotFound);

        // Wasm + Cranelift is an unsupported combination in CLI dispatch and omitted from Wasm backends.
        assert!(!wasi.backends.contains(&"cranelift"));
        assert!(!freestanding.backends.contains(&"cranelift"));
        assert!(
            crate::native::wasm_backend(TargetProfile::WASM32_WASIP1, Some("cranelift")).is_err()
        );
        assert!(
            crate::native::wasm_backend(TargetProfile::WASM32_UNKNOWN, Some("cranelift")).is_err()
        );
    }

    #[test]
    fn feature_catalog_is_sorted_unique_and_covers_supported_restricted_and_unsupported() {
        let mut ids: Vec<&str> = FEATURES.iter().map(|f| f.id).collect();
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        assert_eq!(ids, sorted, "FEATURES must stay sorted by id");
        ids.dedup();
        assert_eq!(ids.len(), FEATURES.len(), "duplicate feature id");

        // Every feature carries non-empty evidence and valid status/maturity.
        for f in FEATURES {
            assert!(!f.evidence.is_empty(), "missing evidence on {}", f.id);
            assert!(
                matches!(f.status, "supported" | "restricted" | "unsupported"),
                "unexpected status {} on {}",
                f.status,
                f.id
            );
            assert!(
                matches!(f.maturity, "stable" | "beta" | "planned"),
                "unexpected maturity {} on {}",
                f.maturity,
                f.id
            );
            // Every feature alias resolves unambiguously back to its canonical id.
            for alias in f.aliases {
                assert_eq!(
                    resolve_with_aliases(alias, FEATURES, |x| x.id, |x| x.aliases),
                    AliasMatch::Alias(f.id),
                    "alias `{alias}` for `{}` must resolve unambiguously",
                    f.id
                );
            }
        }

        // Verify supported, restricted, unsupported, and unknown lookup outcomes explicitly.
        assert!(
            matches!(lookup_feature("contracts"), ItemLookup::Found { canonical_id, .. } if canonical_id == "contracts")
        );
        assert!(
            matches!(lookup_feature("wasm"), ItemLookup::Found { canonical_id, .. } if canonical_id == "webassembly")
        );
        assert!(
            matches!(lookup_feature("scoped-threads"), ItemLookup::Found { canonical_id, .. } if canonical_id == "scoped-threads")
        );
        assert!(
            matches!(lookup_feature("tailrec"), ItemLookup::Found { canonical_id, .. } if canonical_id == "tailrec")
        );
        assert!(
            matches!(lookup_feature("x86_64-pc-windows-msvc"), ItemLookup::Found { canonical_id, .. } if canonical_id == "x86_64-pc-windows-msvc")
        );
        assert_eq!(lookup_feature("nonexistent_feature"), ItemLookup::NotFound);
    }
}
