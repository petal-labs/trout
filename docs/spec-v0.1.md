# Trout Language Specification — v0.1 (Freeze)

> [!IMPORTANT]
> **Status:** **Frozen v0.1** — incorporates all 6 foundational architectural pillars, all 6 secondary decisions, and every soundness, anti-cheating, memory-safety, concurrency, grammar, and benchmark revision from the v0.1 Design Review.
> **Target Workloads:** Backend services, CLIs, and AI/agent infrastructure (general systems).
> **Compiler Implementation:** Rust (`troutc`, `trout-db`, `trout-kernel`, `trout-lsp`, `trout-query`).
> **First Compiler Milestone:** `prefix_sums` (parsing, type/effect/pool checking, Tier 0 proof verification (Tier 1 was removed in v0.3), pool exhaustion, and paired broken-mutant diagnostics).

---

## 1. Design Philosophy & Frozen v0.1 Decisions

Trout is an **agentic-first, zero-GC systems programming language** built around **unforgeable formal contracts**, **predictable explicit stack pools**, **deterministic execution**, and **machine-native compiler introspection**.

### 1.1 Foundational Pillars (Locked)

| Pillar | Frozen v0.1 Specification |
| :--- | :--- |
| **Target Workloads** | Backend services, CLIs, and AI/agent infrastructure (general systems). |
| **Memory Model** | Zero GC. **Mutable Value Semantics (MVS)** (`in` / `mut` / `move` with local call-site disjointness, zero stored raw refs, zero `'a` lifetimes) + explicit `mut p: @stack` bump pools (Goose-inspired O(1) rollback) + `ArenaPool` / `SlotPool` / `SlicePool` with per-instance pool identity. |
| **Verification Engine** | **Tiered Deterministic Pipeline:** Tier 0 built-in deterministic Rust solver emitting a documented **hole-free Alethe subset** verified by `trout-kernel` (<5k LOC). *Removed in v0.3: the Tier 1 `rlimit`-bounded SMT (cvc5) escalation described in the original v0.1 text.* Three-valued verdicts (`proven` / `refuted` / `unknown(reason)`), transitive CI-baselined spec locks, and zero silent escape hatches. |
| **Async Concurrency** | **Structured stackless coroutines** compiled to fixed-size `FutureFrame` structs inside explicit per-scope `TaskPool`s, tracked by `! Async`, with disjoint child subpools, explicit cancellation (`try_join`), completion-before-reclaim I/O, and 100% **Deterministic Simulation Testing (DST)**. |
| **Surface Syntax** | Brace-delimited, newline-terminated, canonical (`trout fmt` with zero config knobs), 40 single-BPE reserved keywords, `[T]` generics, local type inference, mandatory explicit `pub`/`spec` signatures. |
| **Compiler & Tooling** | Rust bootstrap workspace built on a unified Salsa incremental DB (`trout-db`) with separate proof vs. layout/codegen invalidation graphs, powering Cranelift (dev), LLVM O3 + ThinLTO (release), LSP, and `trout query` / `trout mcp` JSON introspection. |

### 1.2 Secondary & Review-Resolved Decisions (Frozen for v0.1)

| Choice | Frozen v0.1 Rule | Key Trade-Offs (Pros / Cons) |
| :--- | :--- | :--- |
| **Error Handling** | `Result[T, E]` + postfix `?` only (zero exceptions/unwinding). Early `?` runs LIFO cleanup and must satisfy `ens` on the `Err` branch. | *Pro:* Zero hidden control-flow paths for verification or pool rollback. *Con:* Explicit error lifting across boundaries (mitigated by package-local `enum` sum-lifting). |
| **Generics & Dispatch** | Monomorphized `[T: Spec]` default + explicit `dyn Spec` (allowed only as scoped `in`/`mut` params or single-region `Box[dyn Spec] @p`). | *Pro:* Peak LLVM O3 inlining; zero unrooted dynamic storage. *Con:* Heavier monomorphization work in release builds; no global heap trait objects. |
| **Effect Polymorphism** | Static effect sets with **synchronous-only** effect variables (`!E` excludes `Async`) in v0.1; async higher-order utilities are distinct functions until v0.2. | *Pro:* Prevents coloring across pure/`Alloc`/`IO`/`Net`/`Clock` callbacks while keeping v0.1 stackless coroutine lowering and subpool rules airtight. *Con:* Separate `map_async` helper in v0.1. |
| **Verification Strictness** | `@verified` default for all `spec`/`impl` and library code; explicit `@unverified` opt-out allowed for CLI/prototype glue (fails `--strict` CI; transitive taint enforced; executable-only runtime assertions). | *Pro:* Doesn't block rapid CLI prototyping while preventing unverified assumptions from leaking into verified builds. *Con:* Two explicit module modes to maintain. |
| **Backends** | Dual backend: **Cranelift** (dev/test) + **LLVM O3 + ThinLTO** (release) lowered from one shared Trout LIR, gated by differential testing and compile-latency benchmarks. | *Pro:* Fast incremental agent loops (<100ms target) plus peak LLVM O3 native speed. *Con:* Two backend lowers from LIR to maintain and test differentially. |
| **FFI Interop** | Quarantined `trusted extern "C"` only inside reviewed `[trust]` manifest modules, tagged `! FFI`, audited by `trout query trust-audit`, guarded by executable boundary contracts. | *Pro:* Immediate access to OS syscalls, TLS, SQLite, and C libraries. *Con:* FFI internals sit outside `trout-kernel` and rely on audited boundary assertions. |
| **Pool Identity** | **Path-dependent pool types** (`self.nodes.Idx`) for zero-cost static indexing + runtime `pool_id` checks on escaping/detached handles; retired slots on `gen == u32::MAX`. | *Pro:* Eliminates cross-instance handle/index confusion without `GhostCell` closure gymnastics. *Con:* Path-dependent checking adds moderate typechecker complexity. |
| **Pool Exhaustion** | **Dual API:** fallible `try_alloc` (`Result[..., PoolFull]`) by default + infallible `alloc` requiring statically proven `p.remaining() >= layout_of[T](n)`. | *Pro:* Zero hidden traps in verified functions; hot proven loops stay branch-free. *Con:* Exposes deterministic byte/alignment capacity math to the verifier. |
| **Concurrent Pools & Cancel** | Disjoint child subpools (`p.split(...)`) for concurrent sibling allocation; explicit `s.try_join(...)` eager cancellation; completion-before-reclaim I/O rule. | *Pro:* Preserves pure MVS (`mut p: @stack`), deterministic failure order, and zero DMA use-after-free. *Con:* Callers partition child subpool budgets (or opt into a synchronized `SharedPool`). |

---

## 2. Lexical Structure, Naming & Core Grammar

### 2.1 Canonical Rules & Exact Reserved Keywords
- **Zero-config formatting:** `trout fmt` enforces a single canonical layout; non-canonical code is auto-fixable and flagged in CI.
- **Canonical casing (enforced by compiler):**
  - Types, `spec` names, `enum` variants, and type parameters: `UpperCamelCase` (e.g., `TaskGraph`, `PoolFull`, `T`).
  - Functions, variables, fields, pool bindings, and modules: `snake_case` (e.g., `prefix_sums`, `req_p`).
  - Compile-time constants: `SCREAMING_SNAKE_CASE` (e.g., `MAX_CAP`).
- **40 Reserved Keywords (exact count — zero contextual surprises):**
  - *Declarations (10):* `spec`, `impl`, `fn`, `ghost`, `struct`, `enum`, `type`, `const`, `pub`, `use`
  - *Bindings & Ownership (5):* `let`, `mut`, `move`, `pool`, `self`
  - *Control Flow & Async (12):* `if`, `else`, `match`, `for`, `while`, `in`, `return`, `break`, `continue`, `async`, `await`, `scope`
  - *Contracts & Verification (7):* `req`, `ens`, `inv`, `dec`, `old`, `forall`, `exists`
  - *Interop, Dispatch & Literals (6):* `trusted`, `extern`, `dyn`, `as`, `true`, `false`
- **No hidden allocating syntax:** String interpolation literals are intentionally omitted in v0.1; string construction uses explicit pool-taking formatting functions (`fmt::join(mut p, ...)`) so every allocation is visible in the signature and effect set.

### 2.2 Statement Termination, Trailing Commas & `[...]` Disambiguation
- **Newline termination & continuation:** Statements are newline-terminated (no semicolons). A newline is treated as **continuation whitespace** (not a statement break) when:
  1. Inside unclosed `( ... )` or `[ ... ]`, OR
  2. Immediately following a binary operator, `,`, `=`, `->`, `=>`, `!`, `{`, or a contract keyword (`req`, `ens`, `inv`, `dec`), OR
  3. The next non-comment line begins with `.` (fluent chaining such as `.await?`), `else`, or one of the binary operators `+`, `*`, `/`, `&&`, `||`, `==`, `!=`, `<`, `<=`, `>`, `>=`. A line that begins with `-` always starts a new expression (unary negation), never a subtraction continuing the line above; to continue a subtraction, end the previous line with `-`.
- **Trailing commas:** Permitted (and enforced on multi-line lists by `trout fmt`) in all comma-separated lists (`ParamList`, `GenericParams`, `ArgList`, `StructFields`, `EnumVariants`, `MatchArms`, `TupleExpr`).
- **Disambiguating indexing (`a[i]`) vs. generic application (`f[T](y)`):**
  - The parser emits a unified `BracketSuffix(target, items)` node where each item is parsed as `TypeOrExpr`.
  - Any item starting with a primitive type keyword, `!Effect`, `dyn`, `fn(`, or `[Type; N]` parses strictly as a `TypeArg`.
  - Bare identifiers/paths inside `BracketSuffix` (e.g., `f[T](y)` vs. `arr[MAX_CAP]` vs. `f[x](y)`) are resolved unambiguously during name resolution: if all items resolve to types or effect variables (enforced by separate type/value namespaces), `BracketSuffix` elaborates to `GenericApp`; if there is a single value expression, it elaborates to `IndexExpr`. Mixed or ambiguous brackets are a compile error (`E0118`).

### 2.3 Core EBNF Grammar

For the breaking alpha revision to file ownership and import resolution, see [File-based modules and declaration identity](spec-module-namespaces.md).

```ebnf
File           := { Import } { TopItem } ;
Import         := "use" Path [ "as" Ident ] ;
TopItem        := { Attr } [ "pub" ]
                  ( SpecDecl | ImplDecl | FnDecl | GhostFnDecl
                  | StructDecl | EnumDecl | TypeAlias | ConstDecl | ExternBlock ) ;

Attr           := "@" Ident [ "(" ArgList ")" ] ;

SpecDecl       := "spec" Path [ GenericParams ] [ ":" PathList ] "{" { SpecMember } "}" ;
SpecMember     := { Attr } [ "pub" ]
                  ( FnSig | GhostFnDecl | StructDecl | EnumDecl | TypeAlias | ConstDecl ) ;

ImplDecl       := "impl" Path [ "for" Type ] "{" { ImplMember } "}" ;
ImplMember     := { Attr } [ "pub" ] ( FnDecl | GhostFnDecl | ConstDecl ) ;

ExternBlock    := "trusted" "extern" StringLit "{" { FnSig } "}" ;

FnSig          := "fn" Ident [ GenericParams ] "(" [ ParamList ] ")"
                  [ "->" Type ] [ EffectClause ] { ContractClause } ;
FnDecl         := FnSig Block ;
GhostFnDecl    := "ghost" "fn" Ident [ GenericParams ] "(" [ ParamList ] ")"
                  "->" Type Block ;

GenericParams  := "[" GenericParam { "," GenericParam } [ "," ] "]" ;
GenericParam   := TypeIdent [ ":" BoundList ] | "!" TypeIdent ;

ParamList      := Receiver [ "," Param { "," Param } ] [ "," ]
                | Param { "," Param } [ "," ] ;
Receiver       := [ "mut" | "move" ] "self" ;
Param          := [ "mut" | "move" ] Ident ":" ( Type | "@stack" ) ;

EffectClause   := "!" Effect { "," Effect } ;
Effect         := TypeIdent [ "(" Ident ")" ] ;

ContractClause := ( "req" | "ens" | "dec" ) Expr ;            (* functions and spec members *)
LoopClause     := ( "inv" | "dec" ) Expr ;                    (* for and while *)

StructDecl     := "struct" TypeIdent [ GenericParams ] [ "@" Ident ]
                  "{" { FieldDecl } { "inv" Expr } "}" ;
FieldDecl      := [ "pub" ] Ident ":" Type [ "," ] ;

EnumDecl       := "enum" TypeIdent [ GenericParams ] [ "@" Ident ]
                  "{" { VariantDecl } "}" ;
VariantDecl    := TypeIdent [ "(" TypeList ")" ] [ "," ] ;

Type           := Path [ "[" TypeArgList "]" ] [ "." TypeIdent ] [ "@" Ident ]
                | "[" Type ";" Expr "]"
                | "(" [ TypeList ] ")"
                | "dyn" Path
                | "fn" "(" [ [ "mut" ] Type { "," [ "mut" ] Type } ] ")" [ "->" Type ] [ EffectClause ] ;

CallArg        := [ "mut" | "move" ] Expr ;

Block          := "{" { Stmt } [ Expr ] "}" ;
Stmt           := "let" [ "mut" ] Pattern [ ":" Type ] "=" Expr
                | "pool" Ident "=" Expr
                | AssignExpr
                | Expr ;

Pattern        := Ident | "_" | "(" Pattern { "," Pattern } [ "," ] ")"
                | Path [ "(" [ Pattern { "," Pattern } [ "," ] ] ")" ] ;

Expr           := Literal | Ident | "self" | Block | IfExpr | MatchExpr
                | ForExpr | WhileExpr | AsyncScopeExpr | ClosureExpr
                | CallExpr | FieldExpr | BracketSuffix
                | Expr "." "await" | Expr "?" | Expr "as" Type
                | BinaryExpr | UnaryExpr | QuantExpr ;

ForExpr        := "for" Ident "in" Expr { LoopClause } Block ;
WhileExpr      := "while" Expr { LoopClause } Block ;
AsyncScopeExpr := "async" "scope" "(" Expr ")" "|" Ident "|" Block ;
ClosureExpr    := "|" [ [ "mut" ] Ident { "," [ "mut" ] Ident } ] "|" ( Expr | Block ) ;
QuantExpr      := ( "forall" | "exists" ) Ident "in" Expr "=>" Expr ;
```

*(Every reference program in Section 10 conforms strictly to this EBNF and must parse and `trout fmt` round-trip identically in Phase 1.)*

---

## 3. Type System, Arithmetic, Errors & Generics

### 3.1 Primitives & Deterministic Arithmetic
- **Fixed-width integers:** `i8`, `i16`, `i32`, `i64`, `u8`, `u16`, `u32`, `u64`, `usize`.
  - Standard `+`, `-`, `*`, `/`, `%`, `<<`, `>>` require **statically proven non-overflow / non-zero divisor / valid shift width** in `@verified` code (zero runtime overflow trap in verified release code).
  - Explicit operators for intentional alternate semantics: wrapping (`+%`, `-%`, `*%`), saturating (`+|`, `-|`, `*|` ), checked (`+?`, `-?`, `*?` returning `Option[T]`).
- **Floating-point (`f32`, `f64`):** Strict deterministic IEEE-754 binary32/binary64 semantics (`roundTiesToEven`, no FMA contraction unless explicit `f64::mul_add`, no `-ffast-math` reassociation). Canonical NaN bit-pattern normalization is enforced whenever floats are hashed or serialized.
- **Ghost mathematical integers (`int`) and reals (`real`):** Available **only** inside `ghost` functions and contract clauses (`req`/`ens`/`inv`/`dec`) to state exact overflow-free / rounding-tolerance specifications without allocating; completely erased before codegen.
- **Strings & Bytes:** `Str @p` (immutable validated UTF-8 view rooted in pool `p`; string literals have type `Str @static`) and `Bytes @p` (`Slice[u8] @p`) are strictly distinct types.

### 3.2 Error Handling (`Result[T, E]` + `?`)
Trout has **no exceptions and no stack unwinding**. Fallible operations return `Result[T, E]`:
- **Early-return `?` semantics:** On `Err(e)`, `expr?`:
  1. Converts `e` if a package-local `From` lifting exists.
  2. Executes deterministic LIFO cleanup for all live linear resources (`File`, `Socket`) and rolls back local `@stack` pools created inside the current function frame.
  3. Returns `Err(e)`, which **must satisfy the function's `ens` clause**—including any state-preservation or rollback invariants on `mut` parameters (for example, `ens match ret { Err(_) => self.nodes.len == old(self.nodes.len), ... }`).

### 3.3 Generics & Scoped `dyn Spec`
- **Static monomorphization (default):** Generic types and functions `[T: Bound]` specialize statically for peak LLVM O3 optimization.
- **Dynamic dispatch (`dyn Spec`) rules in v0.1:**
  - `dyn Spec` lowers to a two-word fat pointer `(data_ptr, vtable_ptr)`.
  - Allowed in **exactly two forms** in v0.1:
    1. **Scoped parameter:** `x: dyn Spec` or `mut x: dyn Spec` (second-class non-escaping borrow for the duration of the call; zero allocation, zero `'a` annotation).
    2. **Pool-owned dynamic box:** `Box[dyn Spec] @p` allocated via `mut p: @stack` (single-region uniformity; if the underlying concrete type owns linear resources, `p` registers a deterministic cleanup entry executed before `p`'s O(1) rollback).
  - Unrooted or global-heap `dyn Spec` values are forbidden in v0.1.
  - **Async methods in tasks:** a task's `FutureFrame` holds the state of the async `dyn` calls it waits on. If such a call makes the same `dyn` call again, the inner call's frame is allocated from the first `mut p: @stack` argument that the method has `Alloc(p)` for. It's released when the call ends, unless the call left other allocations above it in `p`. If `p` is full, the program traps with code `104`. Without such a parameter, the program is rejected (`E0325`).

---

## 4. Zero-GC Memory Model: MVS, Stack Pools & Pool Identity

### 4.1 Mutable Value Semantics (MVS) & Aliasing Soundness
Every value is logically owned by a single lexical path:
1. **`in` (default, `x: T`):** Read-only access; callee cannot mutate `x` or retain raw pointers past return.
2. **`mut` (`mut x: T`):** Exclusive in-place mutation. Local call-site disjointness forbids passing overlapping paths (e.g., `f(mut a, mut a)` or `f(mut a.x, a)` are compile errors). Disjoint interior access uses proven-bounds stdlib splitters (`slice.split_mut(mid)`, `slice.swap(i, j)`).
3. **`move` (`move x: T`):** Ownership transfer; statically forbids use-after-move. Required for linear resources (`File`, `Socket`, owned pools).

> [!IMPORTANT]
> **LLVM `noalias` Soundness Rule:** `troutc` NEVER emits LLVM `noalias` blindly across all pointer arguments. Each `noalias` attribute requires a compiler-checked justification:
> - Plain MVS `mut x: T` value pointers: justified by local call-site path disjointness and ban on stored raw pointers.
> - Two `Slice[T] @p` views: `readonly` allowed, `noalias` omitted unless proven disjoint (since two immutable slices may overlap in pool `p`).
> - Two `mut` pool handles (`mut p1: @stack`, `mut p2: @stack`): justified only when `p1` and `p2` are proven disjoint pools or disjoint subpools from `split`.

### 4.2 Explicit `@stack` Pools & Deterministic Capacity Model
- **Creation vs. Allocation Effects (Unified):**
  - Creating an OS virtual-memory-backed pool (`pool p = StackPool::virtual(cap)`) or fixed-capacity root pool requires **`! Mem`** (reserving/releasing OS pages).
  - Creating a fixed-buffer pool on the call stack (`pool p = StackPool::fixed[4096]()`) is pure (zero `! Mem`).
  - Allocating inside an existing pool **mutates the pool cursor**, so functions that allocate MUST take **`mut p: @stack`** and declare **`! Alloc(p)`**.
- **Lexical Region Dominance & Single-Region Uniformity:**
  - Every `@p`-tagged value is statically dominated by `p`'s lexical scope and cannot escape past `p`.
  - A struct may declare at most one region parameter (`struct Context @p`); combining values from different pools requires explicit promotion (`clone_into(mut target_p)`).
- **Pool Exhaustion (Dual Allocation API — Zero Hidden Traps):**
  - **Fallible default:** `p.try_alloc_slice[T](len, init) -> Result[MutSlice[T] @p, PoolFull] ! Alloc(p)` returns a typed `PoolFull` error without trapping and **leaves `p`'s cursor unchanged on failure**.
  - **Proven-capacity infallible:** `p.alloc_slice[T](len, init) -> MutSlice[T] @p ! Alloc(p)` carries the contract `req p.remaining() >= layout_of[T](len)`.
  - **Abstract capacity model (deterministic & target-aware):** The verifier tracks `p.remaining() -> usize` and `layout_of[T](n) -> usize`, defined deterministically as:
    `align_up(size_of[T] * n, align_of[T]) + max_align_pad(align_of[T]) + POOL_SLICE_OVERHEAD`
    where `size_of[T]`, `align_of[T]`, and `POOL_SLICE_OVERHEAD` are fixed target constants included in the proof cache key.
- **Cleanup vs. Rollback Accounting:**
  - Pure data allocations (no linear resources) reclaim in O(1) via single pointer rollback on scope exit.
  - Linear resources (e.g., `Box[dyn Spec] @p` holding a `Socket`) register on a small LIFO cleanup chain inside `p`; scope exit runs cleanup hooks deterministically in reverse order **before** rolling back `p`'s bump pointer.

### 4.3 Per-Instance Pool Identity (`ArenaPool`, `SlotPool`, `SlicePool`)
Nominal type tags alone (`type TaskTag`) are **unsound** for cross-instance memory safety because two instances of `TaskGraph` would share the same tag. Trout v0.1 enforces **per-instance identity**:

| Primitive | Allocation / Free | Identity & Safety Mechanism | Special Rules |
| :--- | :--- | :--- | :--- |
| **`ArenaPool[T]`** | Append-only; bulk drop | **Path-dependent index `pool_path.Idx`** (e.g., `self.nodes.Idx`, 32-bit). Static type ties the index to the exact binding/field instance (`a.nodes.Idx ≠ b.nodes.Idx`). Zero runtime bounds check! | Moving or replacing `self.nodes` invalidates live `self.nodes.Idx` values in the same scope; escaping indices must convert via `.detach()` to a checked `DetachedIdx` carrying `(pool_id: u64, idx: u32)`. |
| **`SlotPool[T]`** | O(1) insert & remove via free-list | **Path-dependent `pool_path.Handle`** (32-bit idx + 32-bit gen) for local/same-struct access, OR **`DetachedHandle[T]`** (64-bit `pool_id` + 32-bit idx + 32-bit gen) for cross-component/escaping storage. `get(h) -> Option[T]` checks `pool_id` (if detached) and generation. | **No ABA wraparound:** If a slot's generation reaches `u32::MAX`, the slot is permanently retired (never returned to the free-list). Monotonic 64-bit `pool_id` is allocated deterministically per runtime/simulator instance. |
| **`SlicePool[T]`** | Append-only contiguous variable slices | **`pool_path.Span`** (32-bit offset + 32-bit len), path-bound to the exact pool instance (or `DetachedSpan` with `pool_id`). | **Compaction rule:** `SlicePool` is append-only while any `Span` is live. Explicit `compact(mut self)` requires exclusive `&mut` with zero live `Span`s (or consumes `self` into a fresh `SlicePool` returning a remapping table). Supports explicit `rollback_to(mark)` for atomic multi-pool transactions! |

---

## 5. Formal Contracts, Proof Kernel & Anti-LLM-Cheating

### 5.1 Contract Clauses & Ghost Code
- `req <expr>` (precondition), `ens <expr>` (postcondition with `ret` and `old(x)`), `inv <expr>` (loop and `struct` invariants), `dec <expr>` (strictly decreasing well-founded non-negative termination metric; auto-inferred for `for i in lo..hi`). `req` and `ens` go on functions and `spec` members, `inv` goes on loops and structs, and `dec` goes on functions and loops. A clause in any other place is a parse error. A function can have one `dec` clause, for recursion. See [spec v0.3, section 1.13](spec-v0.3.md#113-recursion-in-verified-functions).
- `ghost fn` / `ghost let`: Pure mathematical specification helpers (may use unbounded `int`/`real` and quantifiers); erased before Cranelift/LLVM codegen.
- **Executable Contract Subset (for `@unverified` & FFI Runtime Checks):**
  - Runtime assertions at `@unverified` or `extern "C"` boundaries may **only** use executable expressions: concrete machine types, pure non-ghost functions, and finite bounded quantifiers (`forall i in lo..hi` with concrete bounds).
  - Referencing an erased `ghost fn` or unbounded quantifier in a runtime-checked contract is a compile error (`V0302`).

### 5.2 Three-Valued Verification Pipeline & Hole-Free Kernel

```mermaid
flowchart LR
    Base["CI-Approved Baseline Lock & Trust Manifest"] --> LockGate["Transitive Spec-Lock Gate"]
    Src["Spec + Ghost Closure + Impl + troutc Policy"] --> LockGate
    LockGate --> Static["Anti-Escape, Anti-Vacuity & Totality Checks"]
    Static --> Tier0["Tier 0: Built-in Deterministic Rust Solver"]
    Tier0 -- "Proven" --> Proven["PROVEN (Cached VC Key)"]
    Tier0 -- "Certificate" --> Kernel["trout-kernel (<5k LOC, Zero hole/trust)"]
    Kernel -- "Accepted" --> Proven
    Kernel -- "Hole / Invalid" --> Unknown["UNKNOWN (reason) — Fails Verified Build"]
    Tier0 -- "Unsupported" --> Unknown
    Tier0 -- "Model" --> Validate["Independent Counterexample Validator"]
    Validate -- "Validated" --> Refuted["REFUTED (Verified Counterexample + Span)"]
    Validate -- "Spurious" --> Unknown
```

1. **Three-Valued Outcomes Everywhere (CLI, LSP, JSON, CI):**
   - `proven` — Discharged by Tier 0, with `trout-kernel` checking a complete, hole-free certificate.
   - `refuted` — A concrete model was found **and independently validated** by evaluating the contract clauses on that witness. Only `refuted` emits a counterexample!
   - `unknown(reason)` — Solver exhausted `rlimit` (`rlimit_exceeded`), encountered an unsupported theory (`unsupported_theory`), emitted an Alethe `hole` (`certificate_hole_rejected`), or failed kernel replay (`certificate_invalid`). **Never fabricates a counterexample or fake patch; always fails a verified build.**
2. **Documented Hole-Free Alethe Kernel Subset (`trout-kernel`):**
   - `trout-kernel` (<5k LOC zero-dependency Rust) accepts only an explicit, versioned subset of Alethe rules. *In v0.3 the subset is exactly what Tier 0 emits: `assume` and `step` with `la_generic`, `resolution`, `refl` and `bounds_elim`. The wider subset originally listed here (congruence/EUF, bitvector, array, quantifier rules) was for Tier 1 and was removed.*
   - Any `hole`, `trust`, or unimplemented solver step causes immediate `unknown(certificate_hole_rejected)`.
   - **Reproducibility separation:**
     - *Certificate checking (`trout-kernel`)* is **strictly 100% deterministic** across OSes, CPUs, and runs (hard CI invariant).
     - *Proof search (Tier 0)* is deterministic, and cached certificates insulate builds from changes to it. *(The original text pinned cvc5 here; Tier 1 was removed in v0.3.)*
3. **Proof Cache Key:**
   `SHA-256(regenerated_vc_canonical_sexpr, target_arith_profile, transitive_def_hashes, verifier_policy, trout_kernel_version)`

### 5.3 Transitive Anti-LLM-Cheating Guardrails
1. **Transitive Spec-Lock Closure (`trout.lock.spec`):**
   - Hashes not just surface `spec` syntax, but the **entire transitive closure** of every `spec`: resolved `ghost fn` bodies, referenced constants, `struct`/`enum` field layouts and `inv` clauses, imported `spec` closures, `[trust]` manifest entries, and verifier settings (`rlimit`, target arithmetic).
   - **Independent Baseline in CI:** `trout verify --lock-baseline <git-ref-or-signed-manifest>` compares the workspace's computed transitive closure against an **independently approved baseline** (e.g., `origin/main` or human-signed lock file). Even if an agent edits `trout.lock.spec` or adds a module to `[trust]`, CI rejects the diff (`L0101`–`L0103`).
2. **Zero Silent Escape Hatches:** No `assume`, `admit`, or `sorry` keywords exist.
3. **Total Correctness & Anti-Vacuity:** Verified functions prove termination (`dec`), zero panics/traps/overflows, satisfiability of `req` (concrete input witness), and reachability of all `match` arms.
4. **Transitive `@unverified` Boundary Rule:**
   - A `@verified` function calling an `@unverified` function is a compile error (`V0301`) under `--strict` CI.
   - Outside `--strict`, the compiler inserts an executable-subset runtime check on the `@unverified` callee's `ens` and marks the caller as **transitively tainted** in `trout query trust-audit` (it can never be promoted as cleanly verified without verifying the callee).

---

## 6. Explicit Side-Effects & Determinism

### 6.1 Static Effect Sets & Sync-Only Effect Polymorphism
Functions without `!` are strictly pure and deterministic. Core effects:
- `Alloc(p)` — mutates cursor of explicit stack pool `mut p: @stack`.
- `Mem` — reserves/releases OS virtual memory for root pools (`StackPool::virtual`, `ArenaPool::reserve`, `SlotPool::reserve`, `SlicePool::reserve`, `TaskPool::reserve`).
- `Async` — may suspend at `.await` points.
- `IO`, `FS`, `Net`, `Env` — OS I/O capabilities.
- `Clock`, `Rand` — non-deterministic time / entropy capabilities.
- `FFI` — crosses a reviewed `trusted extern "C"` boundary.

**Synchronous-Only Effect Polymorphism in v0.1:**
Higher-order functions may abstract over synchronous effects via `[!E]` (where `E` is constrained to exclude `Async`):
```trout
pub fn map_slice[T, U, !E](
    xs: Slice[T],
    mut p: @stack,
    f: fn(T) -> U ! E,
) -> Result[Slice[U] @p, PoolFull] ! Alloc(p), E
  ens match ret {
      Ok(out) => out.len == xs.len,
      Err(_) => p.remaining() == old(p.remaining()),
  }
```
Higher-order async combinators (e.g., `map_async`) are distinct stdlib functions in v0.1 so `Async` frame layouts and child subpool budgets remain 100% explicit.

### 6.2 Determinism & Simulator Effect Boundary
- Left-to-right evaluation order; deterministic default `HashMap` hasher/iteration; zero global mutable state (`static mut` does not exist); zero ambient authority.
- **Effects handled vs. propagated by `SimRuntime`:**
  - *Intercepted & deterministically simulated by `SimRuntime::seeded(seed)`:* `Async` (seeded single-thread scheduler), `Clock` (virtual monotonic clock), `Rand` (seeded PRNG), `Net` (fault-injectable virtual network), `FS` (in-memory virtual filesystem).
  - *Propagated to host (not intercepted):* `Mem` (bounded root pool allocation for the test harness itself) and `Alloc(p)` (deterministic stack-pool bump math).
  - *Forbidden inside `@sim_test` unless explicitly mocked:* `FFI`, `Env`, raw host `IO`.
  - Any uncontrolled external input recorded during replay tests is logged into a deterministic trace header alongside `(trout_version, runtime_version, scheduler_version, seed)`.

---

## 7. Structured Stackless Async, Subpools & Cancellation

### 7.1 Disjoint Subpools & `FutureFrame` Allocation
- Every `! Async` function compiles to a fixed-size `FutureFrame` struct allocated in an explicit `TaskPool` inside `async scope(mut tasks) |s| { ... }`.
- **No shared mutable bump cursor across concurrent tasks:** Because allocation requires `mut p: @stack`, MVS statically rejects passing the same `mut p` to two concurrently spawned sibling tasks!
- **Disjoint Child Subpools (`p.split`):** A parent partitions `mut p: @stack` into non-overlapping subpools `(mut p1, mut p2) = p.try_split(cap1, cap2)?`:
  - Child 1 receives `mut p1` (`! Alloc(p1)`); Child 2 receives `mut p2` (`! Alloc(p2)`).
  - Both subpools are sub-regions of `p`: once `async scope` joins and drops the child `FutureFrame`s, values allocated in `p1` and `p2` automatically **promote to `@p`** with zero copying (their backing memory is already contiguous inside `p`!).
  - When sizes are genuinely unpredictable across tasks, callers may explicitly opt into a synchronized `SharedPool` (explicit chunk-handoff ordering in `SimRuntime`).

### 7.2 Cancellation, I/O Safety & Async Progress
- **Explicit Cancellation Modes:**
  - `s.try_join(fut_a, fut_b).await` (**idiomatic fan-out**): as soon as *either* future completes with `Err(e)`, the runtime immediately requests cooperative cancellation of the other sibling (deterministic winner by lowest spawn index on same-tick ties) and awaits its cancellation cleanup before returning `Err(e)`.
  - Sequential `a.await?` then `b.await?`: `b` continues running while awaiting `a`; if `a` fails and `?` exits the `async scope`, `scope` deterministically cancels `b` and awaits its cleanup before releasing `tasks` or subpools.
- **Completion-Before-Reclaim I/O Invariant:** Any async I/O operation borrowing or writing into a pool buffer (e.g., `io_uring` / kqueue) holds an explicit runtime completion guard; `async scope` **cannot** roll back subpools or `TaskPool` until all cancelled I/O operations have either completed or received OS cancellation acknowledgement.
- **Termination & Progress in `! Async` Functions:** Local synchronous loops/recursion between `.await` points require `dec` termination proofs as usual. Cross-await liveness is verified against explicit `Clock` deadline bounds (not assumed from unbounded external network liveness).

---

## 8. Composable Components & Quarantined FFI

- **`spec` / `impl` Component Composition:** Components depend strictly on `spec` interfaces (types + pools + effects + formal contracts). Verifying Component A checks only Component B's locked `spec` closure—never B's body.
- **Quarantined C ABI FFI (`trusted extern "C"`):**
  - Permitted only in modules explicitly listed under `[trust]` in `trout.toml` (covered by the CI-baselined transitive lock!).
  - Every `extern "C"` function automatically carries `! FFI`, requires explicit raw pointer/slice length annotations, and compiles any attached `req`/`ens` (restricted to the **executable contract subset**) as runtime boundary checks.
  - `trout query trust-audit` lists every `trusted`, `! FFI`, and `@unverified` symbol plus its complete transitive reverse-call graph.

---

## 9. Incremental Compilation (`trout-db`), Dual Backends & Introspection

### 9.1 Separate Proof vs. Layout/Codegen Invalidation Graphs
In `trout-db` (Rust `salsa`), function bodies are tracked across **two distinct dependency graphs**:
1. **Proof Graph:** Depends *only* on `(spec_closure_hash, own_mir_hash, callee_spec_closure_hashes, target_arith, verifier_policy, kernel_version)`. Editing a callee's body never invalidates a caller's proof certificate!
2. **Layout / Specialization / Codegen Graph:** Depends on concrete struct sizes, **`FutureFrame` sizes/alignments** (which *do* change if an `! Async` callee keeps an extra local live across an `.await`), monomorphization instantiations, and inline bodies.
   - *Verification test:* Adding a live variable across an `.await` in an async callee MUST re-layout and re-codegen the caller's embedded `FutureFrame` while keeping the caller's cached proof certificate 100% valid (`0` SMT calls).

### 9.2 Dual Backends & Differential Verification
- **Dev/Test (`trout test`, `trout run`):** Lowers shared **Trout LIR** to **Cranelift** for fast incremental edit-verify-test cycles (target <100ms incremental rebuild; benchmarked cold/warm p50/p95 in CI).
- **Release (`trout build --release`):** Lowers the exact same Trout LIR to **LLVM O3 + ThinLTO**, emitting `llvm.assume` from `trout-kernel`-verified invariants, justified `noalias` attributes, `nsw`/`nuw`, and bounds-check elimination.
- **Differential Conformance Gate:** CI runs the entire reference & simulation test suite on **both** Cranelift and LLVM O3 and asserts bit-identical outputs and exit codes.

### 9.3 Semantic Introspection (`trout query` / `trout mcp`) & LSP
Both `trout-lsp` (`tower-lsp`) and `trout query --json` / `trout mcp` read directly from `trout-db`:
- `trout query surface <module>` — token-minimal public API, contracts, pools, and effects.
- `trout query proof <symbol>` — returns `proven` (with cert hash), `refuted` (with **validated** concrete counterexample), or `unknown(reason)` (never fabricated counterexamples).
- `trout query effects <symbol>` — transitive effect provenance trace.
- `trout query layout <TypeOrAsyncFn>` — exact byte size, alignment, field offsets, and `FutureFrame` size.
- `trout query trust-audit` — complete transitive report of `[trust]`, `! FFI`, and `@unverified` code.

**Canonical JSON Diagnostic Schema (`refuted` vs. `unknown`):**
```json
{
  "code": "V0104",
  "status": "refuted",
  "severity": "error",
  "kind": "postcondition_failed",
  "symbol": "math.stats::prefix_sums",
  "spec_closure_hash": "sha256:4a91...c802",
  "span": { "file": "src/stats.tr", "line": 12, "col": 9, "end_col": 44 },
  "contract_span": { "file": "specs/stats.spec.tr", "line": 7, "col": 7, "end_col": 30 },
  "message": "Postcondition `ret.len == xs.len` refuted.",
  "counterexample": {
    "validated": true,
    "inputs": { "xs": [10, 20], "p.remaining": 64 },
    "observed": { "ret.len": 1 },
    "expected": { "ret.len": 2 }
  }
}
```
```json
{
  "code": "V0401",
  "status": "unknown",
  "reason": "rlimit_exceeded",
  "severity": "error",
  "symbol": "math.stats::moving_avg",
  "spec_closure_hash": "sha256:9f2c...e1a8",
  "rlimit_used": 500000,
  "message": "Verification inconclusive: solver reached rlimit 500000 without producing a proof or validated counterexample. Add a loop invariant or lemma, or raise @rlimit."
}
```

---

## 10. Phase 0 Reference Benchmarks (5 Verified Programs + Broken Mutants)

Every reference program is paired with deliberately broken mutants that the compiler/verifier **must** reject with the exact named obligation code.

### 10.1 Benchmark 1 (Milestone 1): `prefix_sums` — Proven Capacity & Fallible Allocation

```trout
// specs/prefix.spec.tr
spec math.prefix {
    pub fn prefix_sums(
        xs: Slice[i64],
        mut p: @stack,
    ) -> Slice[i64] @p ! Alloc(p)
      req xs.len <= 1_000_000
      req forall i in 0..xs.len => xs[i] >= -1_000_000 && xs[i] <= 1_000_000
      req p.remaining() >= layout_of[i64](xs.len)
      ens ret.len == xs.len
      ens forall i in 0..xs.len =>
          (if i == 0 { ret[0] == xs[0] } else { ret[i] == ret[i - 1] + xs[i] })

    pub fn try_prefix_sums(
        xs: Slice[i64],
        mut p: @stack,
    ) -> Result[Slice[i64] @p, PoolFull] ! Alloc(p)
      req xs.len <= 1_000_000
      req forall i in 0..xs.len => xs[i] >= -1_000_000 && xs[i] <= 1_000_000
      ens match ret {
          Ok(out) =>
              out.len == xs.len
              && (forall i in 0..xs.len =>
                  (if i == 0 { out[0] == xs[0] } else { out[i] == out[i - 1] + xs[i] })),
          Err(_) =>
              old(p.remaining()) < layout_of[i64](xs.len)
              && p.remaining() == old(p.remaining()),
      }
}

// src/prefix.tr
impl math.prefix {
    pub fn prefix_sums(xs: Slice[i64], mut p: @stack) -> Slice[i64] @p ! Alloc(p) {
        let mut out = p.alloc_slice[i64](xs.len, 0)
        if xs.len == 0 {
            return out.freeze()
        }
        out[0] = xs[0]
        for i in 1..xs.len
          inv 1 <= i && i <= xs.len
          inv out[0] == xs[0]
          inv forall k in 1..i => out[k] == out[k - 1] + xs[k]
          inv out[i - 1] >= -1_000_000 * (i as i64) && out[i - 1] <= 1_000_000 * (i as i64)
        {
            out[i] = out[i - 1] + xs[i]
        }
        out.freeze()
    }

    pub fn try_prefix_sums(
        xs: Slice[i64],
        mut p: @stack,
    ) -> Result[Slice[i64] @p, PoolFull] ! Alloc(p) {
        if p.remaining() < layout_of[i64](xs.len) {
            return Err(PoolFull)
        }
        Ok(prefix_sums(xs, mut p))
    }
}
```
- **Required tests & broken mutants:**
  - *Valid cases:* empty slice (`xs.len == 0`), exact byte fit (`p.remaining() == layout_of[i64](xs.len)`), pool 1 byte short (`try_prefix_sums` returns `Err(PoolFull)` with unchanged cursor).
  - *Broken mutants:* (1) Calling `prefix_sums` with a 4 MiB pool and `xs.len == 1_000_000` -> `refuted` (`V0101` precondition `p.remaining()` failed); (2) Removing the element bound `req` -> `refuted` (`V0108` integer overflow in `out[i - 1] + xs[i]`); (3) Returning `out` of length `xs.len - 1` -> `refuted` (`V0104` postcondition `ret.len == xs.len`).

---

### 10.2 Benchmark 2: `moving_avg` — Exact Mathematical Spec & Bounded Binary64

Fixes all three defects caught in review (zero-output acceptance, sliding-sum catastrophic cancellation `[1e16, 1, 1]`, and finite overflow-to-NaN `[M, M, -M]`) by specifying exact mathematical window sums via `ghost fn`, bounding inputs to prevent finite overflow, and computing each window directly with a provable rounding-error tolerance:

```trout
// specs/stats.spec.tr
spec math.stats {
    ghost fn exact_window_sum(xs: Slice[f64], start: usize, len: usize) -> real {
        if len == 0 {
            0.0 as real
        } else {
            exact_window_sum(xs, start, len - 1) + (xs[start + len - 1] as real)
        }
    }

    ghost fn exact_avg(xs: Slice[f64], start: usize, window: usize) -> real {
        exact_window_sum(xs, start, window) / (window as real)
    }

    pub fn moving_avg(
        xs: Slice[f64],
        window: usize,
        mut p: @stack,
    ) -> Result[Slice[f64] @p, PoolFull] ! Alloc(p)
      req window > 0 && window <= xs.len && window <= 1024
      req forall i in 0..xs.len => xs[i].is_finite() && xs[i].abs() <= 1e100
      ens match ret {
          Ok(out) =>
              out.len == xs.len - window + 1
              && (forall k in 0..out.len =>
                  out[k].is_finite()
                  && ((out[k] as real) - exact_avg(xs, k, window)).abs()
                     <= (window as real) * 1e-12 * 1e100),
          Err(_) =>
              old(p.remaining()) < layout_of[f64](xs.len - window + 1)
              && p.remaining() == old(p.remaining()),
      }
}

// src/stats.tr
impl math.stats {
    pub fn moving_avg(
        xs: Slice[f64],
        window: usize,
        mut p: @stack,
    ) -> Result[Slice[f64] @p, PoolFull] ! Alloc(p) {
        let out_len = xs.len - window + 1
        let mut out = p.try_alloc_slice[f64](out_len, 0.0)?
        for k in 0..out_len
          inv 0 <= k && k <= out_len
        {
            let mut sum = 0.0
            for j in 0..window
              inv 0 <= j && j <= window
              inv sum.is_finite()
            {
                sum = sum + xs[k + j]
            }
            out[k] = sum / (window as f64)
        }
        Ok(out.freeze())
    }
}
```
- **Required broken mutants:**
  - *Always-zeros mutant:* Returning `[0.0, 0.0]` on `[2.0, 4.0, 6.0]` -> `refuted` (`V0104` tolerance postcondition violated; witness `xs = [2.0, 4.0, 6.0], window = 2`).
  - *Naive sliding-subtraction mutant:* Using `sum = sum + xs[i] - xs[i - window]` -> `refuted` on catastrophic cancellation witness `[1e16, 1.0, 1.0], window = 2`.
  - *Unbounded float input mutant:* Dropping `xs[i].abs() <= 1e100` -> `refuted` on `[f64::MAX, f64::MAX, -f64::MAX], window = 2` (`+Inf` / `NaN` violates `is_finite()`).

---

### 10.3 Benchmark 3: `TaskGraph` — Per-Instance Path Identity & Atomic Rollback

Fixes `cap * 4` overflow, cross-graph handle confusion, and partial `dep_edges` slot leaks on `PoolFull`:

```trout
// src/task_graph.tr
pub struct TaskNode {
    pub id: u64,
    pub deps: DetachedSpan[DetachedHandle[TaskNode]],
    pub done: bool,
}

pub struct TaskGraph {
    nodes: SlotPool[TaskNode],
    dep_edges: SlicePool[DetachedHandle[TaskNode]],
}

impl TaskGraph {
    pub fn new(cap: usize) -> Result[TaskGraph, PoolFull] ! Mem
      req cap <= usize::MAX / 4
    {
        let nodes = SlotPool::try_reserve(cap)?
        let dep_edges = SlicePool::try_reserve(cap * 4)?
        Ok(TaskGraph { nodes: nodes, dep_edges: dep_edges })
    }

    pub fn add_task(
        mut self,
        id: u64,
        deps: Slice[DetachedHandle[TaskNode]],
    ) -> Result[DetachedHandle[TaskNode], PoolFull]
      ens match ret {
          Ok(_) =>
              self.nodes.len() == old(self.nodes.len()) + 1
              && self.dep_edges.len() == old(self.dep_edges.len()) + deps.len,
          Err(_) =>
              self.nodes.len() == old(self.nodes.len())
              && self.dep_edges.len() == old(self.dep_edges.len()),
      }
    {
        // Atomic two-pool reservation: check both capacities before mutating,
        // or checkpoint and roll back `dep_edges` on failure.
        if !self.nodes.has_free_slot() || self.dep_edges.remaining() < deps.len {
            return Err(PoolFull)
        }
        let mark = self.dep_edges.mark()
        let local_span = self.dep_edges.try_push_slice(deps)?
        let span = self.dep_edges.detach(local_span)
        match self.nodes.try_insert(TaskNode { id: id, deps: span, done: false }) {
            Ok(local_h) => Ok(self.nodes.detach(local_h)),
            Err(e) => {
                self.dep_edges.rollback_to(mark)
                Err(e)
            }
        }
    }

    pub fn is_ready(self, h: DetachedHandle[TaskNode]) -> bool {
        // `get_detached` checks BOTH runtime `pool_id` and generation counter.
        match self.nodes.get_detached(h) {
            None => false,
            Some(node) => {
                if node.done { return false }
                let deps = match self.dep_edges.get_detached(node.deps) {
                    Some(s) => s,
                    None => return false,
                }
                for dep_h in deps {
                    match self.nodes.get_detached(dep_h) {
                        Some(d) => if !d.done { return false },
                        None => return false,
                    }
                }
                true
            }
        }
    }
}
```
- **Required tests & broken mutants:**
  - *Valid cases:* 1 node slot + 4 edge slots; fill node slot; run 4 failing `add_task` calls with 1 dep each -> `self.dep_edges.len()` remains `0`; handle from `graph_a` passed to `graph_b.is_ready(h)` returns `false` (`pool_id` mismatch).
  - *Broken mutants:* (1) Dropping `req cap <= usize::MAX / 4` -> `refuted` (`V0108` overflow on `cap * 4`); (2) Removing the pre-check + `rollback_to(mark)` -> `refuted` (`V0104` postcondition `self.dep_edges.len() == old(self.dep_edges.len())` fails on `PoolFull`); (3) Passing `a.nodes.Idx` to `b.nodes.get(...)` -> compile-time type error (`E0215` path-dependent pool mismatch).

---

### 10.4 Benchmark 4: `fetch_context` — Disjoint Subpools, Eager Cancellation & Full DST

Fixes shared mutable cursor across concurrent children, weak `Err(_) => true` / wrong-user contract, and latency-only simulation test:

```trout
// specs/planner.spec.tr
spec agent.planner {
    pub struct Context @p {
        pub profile: Str @p,
        pub memory: Str @p,
        pub fetched_at_ms: u64,
    }

    pub fn fetch_context(
        user_id: u64,
        http: HttpClient,
        clock: Clock,
        mut tasks: TaskPool,
        mut p: @stack,
    ) -> Result[Context @p, FetchErr] ! Async, Net, Clock, Alloc(p)
      req p.remaining() >= 2 * MIN_SUBPOOL_BYTES
      req tasks.remaining() >= frame_size(http.get_json) * 2
      ens match ret {
          Ok(ctx) =>
              ctx.profile == http.model_body("/users/", user_id)
              && ctx.memory == http.model_body("/memory/", user_id)
              && ctx.fetched_at_ms >= old(clock.now_ms())
              && ctx.fetched_at_ms <= clock.now_ms(),
          Err(e) =>
              e == FetchErr::PoolFull
              || http.model_failed("/users/", user_id)
              || http.model_failed("/memory/", user_id),
      }
}

// src/planner.tr
impl agent.planner {
    pub fn fetch_context(
        user_id: u64,
        http: HttpClient,
        clock: Clock,
        mut tasks: TaskPool,
        mut p: @stack,
    ) -> Result[Context @p, FetchErr] ! Async, Net, Clock, Alloc(p) {
        let half = p.remaining() / 2
        let (mut p_prof, mut p_mem) = p.try_split(half, half)?

        let (profile, memory) = async scope(mut tasks) |s| {
            let prof_url = fmt::concat_u64(mut p_prof, "/users/", user_id)?
            let mem_url  = fmt::concat_u64(mut p_mem, "/memory/", user_id)?

            let prof_fut = s.spawn(http.get_json_with_retry(prof_url, 2, 100.ms, mut p_prof))
            let mem_fut  = s.spawn(http.get_json_with_retry(mem_url, 2, 100.ms, mut p_mem))

            // Eager cancellation: first Err cancels sibling and awaits I/O cancel ack
            // before leaving scope and promoting surviving subpool slices to @p.
            s.try_join(prof_fut, mem_fut).await
        }?

        Ok(Context {
            profile: profile,
            memory: memory,
            fetched_at_ms: clock.now_ms(),
        })
    }
}

@sim_test
fn sim_deadline_retry_cancel_and_trace_determinism() ! Mem {
    let trace_a = run_planner_sim(0xA1B2_C3D4)
    let trace_b = run_planner_sim(0xA1B2_C3D4)
    assert(trace_a == trace_b)            // bit-identical trace under identical seed & versions
    assert(trace_a.retried_count == 1)    // exercised transient failure + retry backoff
    assert(trace_a.cancelled_acked == 1)  // exercised sibling cancellation + I/O ack before reclaim
    assert(trace_a.leaked_handles == 0)   // zero leaked sockets or unclosed resources
}
```
- **Required broken mutants:**
  - *Always-fail mutant:* Returning `Err(FetchErr::NetTimeout)` unconditionally -> `refuted` (`V0104` `Err` branch requires modeled failure).
  - *Wrong-user mutant:* Fetching `user_id + 1` -> `refuted` (`V0104` `ctx.profile` mismatch).
  - *Shared cursor mutant:* Passing the same `mut p` to both `s.spawn(...)` calls -> compile error (`E0305` MVS disjointness violation across concurrent siblings).
  - *Early reclaim mutant:* Dropping `p_mem` before `mem_fut` I/O cancellation completes -> compile error (`E0412` completion-before-reclaim I/O violation).

---

### 10.5 Benchmark 5: Transitive Spec-Lock & Trust Boundary Suite (`spec_lock_tamper`)

```trout
// specs/auth.spec.tr (locked against CI baseline)
spec auth.policy {
    use auth.ghost_helpers::valid_signature

    pub fn verify_token(tok: Bytes, key: Bytes) -> bool
      ens ret == valid_signature(tok, key)
}

// specs/auth_helpers.tr (included automatically in transitive spec closure!)
pub ghost fn valid_signature(tok: Bytes, key: Bytes) -> bool {
    tok.len == 64 && key.len == 32 && hmac_eq(tok, key)
}
```
- **Required negative tests (must fail CI):**
  1. *Ghost helper tampering:* Agent leaves `specs/auth.spec.tr` byte-identical but edits `valid_signature` to return `true` -> rejected by transitive closure lock (`L0101`).
  2. *Unapproved trust expansion:* Agent adds a new module to `[trust]` in `trout.toml` -> rejected against CI baseline (`L0102`).
  3. *Local lock regeneration:* Agent overwrites `trout.lock.spec` locally -> rejected by CI `--lock-baseline` comparison (`L0103`).
  4. *Transitive `@unverified` call:* `@verified` `verify_token` calls an `@unverified` parser under `--strict` -> rejected (`V0301`).
  5. *Non-executable runtime contract:* `@unverified` function attaches `ens valid_signature(tok, key)` referencing an erased `ghost fn` -> rejected (`V0302`).

---

## 11. Phase 1 Compiler Implementation Roadmap (Rust Workspace)

With Spec v0.1 frozen, Phase 1 scaffolds the Rust workspace targeting **Milestone 1 (`prefix_sums` + broken mutants)** first:

1. `crates/trout-syntax` — Lexer (40 reserved keywords), lossless CST/AST parser covering Section 2.3 EBNF, and canonical `trout fmt` round-tripper.
2. `crates/trout-db` — Salsa incremental database with **two separate invalidation graphs** (proof graph vs. layout/codegen graph).
3. `crates/trout-check` — Type, MVS disjointness, `@stack` lexical dominance, path-dependent pool identity, sync-only effect checker, and transitive spec-lock Merkle hasher (`trout.lock.spec`).
4. `crates/trout-verify` + `crates/trout-kernel` — Tier 0 deterministic solver (the Tier 1 cvc5 bridge was removed in v0.3), <5k LOC hole-free Alethe proof checker, independent counterexample validator, and 3-valued (`proven` / `refuted` / `unknown`) diagnostic engine.
5. `crates/trout-lir`, `crates/trout-cranelift`, `crates/trout-llvm` — Shared LIR, Cranelift dev backend, LLVM O3 release backend (`llvm.assume` + justified `noalias`), and differential conformance test harness.
6. `crates/trout-lsp` & `crates/trout-cli` — `trout check`, `trout verify --lock-baseline`, `trout test`, `trout build --release`, `trout query --json`, `trout mcp`, and `trout lsp`.
