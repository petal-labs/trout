---
name: trout
description: Teaches coding agents idiomatic Trout systems programming, Mutable Value Semantics (MVS), deterministic @stack pool budgeting, provable req/ens/inv/dec contracts, capability-safe trout.toml dependencies, and trout mcp edit-verify-test workflows. Activate whenever reading, writing, verifying, debugging, testing, or packaging Trout (.tr) code or trout.toml projects.
---

# Trout Coding Agent Skill

Trout is an agentic-first systems language combining **Mutable Value Semantics (MVS)**, **deterministic region-scoped pools (`@stack`)**, **explicit algebraic effects (`! ...`)**, and **SMT-backed formal verification (`req`/`ens`/`inv`/`dec`)**.

## 1. MCP-First Edit-Verify-Test Loop

When `trout mcp` is connected, query semantic structure directly instead of grepping raw source files.

### Introspection Tools (Read Before Editing)

| Tool | Purpose |
| --- | --- |
| `trout_surface` | Token-minimal public signatures, contracts, pools, and effects across a `manifest` or `files` |
| `trout_namespace` | List child modules and public declarations, or look up references and implementations by qualified symbol. Results include canonical declaration IDs and source spans. |
| `trout_definition` | Exact `file`, `line`, and `column` for any symbol or `Type::method` |
| `trout_effects` | Explicit effect map per symbol |
| `trout_layout` | Struct byte sizes/alignments and `! Async` `FutureFrame` sizes |
| `trout_trust_audit` | Lists all `trusted extern`, `@unverified`, `[trust]`, FFI libs, and transitive taint |

Start with `trout_namespace` and `query="modules"` on the target manifest. Pass a child’s public path to `query="surface"` as `module`, then its qualified declaration path to `query="references"` as `symbol`. Compare `declaration_id` when two names may be aliases. For a change behind a public re-export, use the canonical definition to edit the implementation and the public path to check the consumer.

### Edit-Verify-Test Tools (Run After Every Edit)

1. **`trout_fmt`** — Canonicalize formatting (`check: false, write: true` or in-memory `source`).
2. **`trout_check`** — Verify MVS disjointness, `@stack` pool effects, linear handles, and dependency capabilities (`strict: true`).
3. **`trout_verify`** — Run the built-in Tier 0 prover, whose Alethe certificates `trout-kernel` checks, and inspect 3-valued verdicts (`proven` / `refuted` / `unknown`).
4. **`trout_test`** — Compile and execute `@test` and `@sim_test` suites natively (`backend: "cranelift"` or `release: true`, deterministic `seed`).
5. **`trout_run`** — Compile and run `fn main()` natively and inspect `exit_code`, `stdout`, and `stderr`.
6. **`trout_sim`** — Verify deterministic virtual-clock replay for a seed (`deterministic: true`, `leaked_handles: 0`).
7. **`trout_spec_lock`** — Check transitive spec/ghost/trust hashes against an approved `baseline` `trout.lock.spec`.

From a package directory or any subdirectory, these commands use the nearest `trout.toml`. The manifest supplies the source set and executable entry point.

```bash
trout check
trout verify
trout test
trout run
trout run -- input.txt --verbose   # everything after -- goes to the program
```

For automation, request JSON and strict verification. Use `--manifest path/to/trout.toml` to select a different project, or pass a `.tr` file to work on a standalone program.

```bash
trout fmt --check src/*.tr
trout check --json --manifest trout.toml
trout verify --strict --json --manifest trout.toml
trout test --json --manifest trout.toml
trout run --json --manifest trout.toml
trout sim --seed 0xA1B2_C3D4 --json
trout spec lock --manifest trout.toml -o trout.lock.spec
```

---

## 2. Idiomatic Mutable Value Semantics (MVS)

Trout has no garbage collector and no lifetime borrow checker. Ownership and mutation are explicit at both parameter and call sites:

- **Default (`in`)**: read-only value (`x: Slice[i64]`).
- **`mut`**: exclusive mutable projection (`mut acc: Account`, `mut p: @stack`) — callers MUST write `mut` at the call site (`acct.credit(40)`, `alloc_buf(mut p)`).
- **`move`**: ownership transfer for linear handles (`net::close_stream(move client)`).
- **Call-site disjointness (`E0304`)**: never pass overlapping paths if either argument is `mut` (`swap(mut a, mut a)` or `use_both(mut a, a)` is rejected).
- **Concurrent disjointness (`E0305`)**: never share one `mut p: @stack` across sibling `s.spawn(...)` tasks. Split first with `p.try_split(...)`:

```trout
pub fn split_and_spawn_pattern(
    mut tasks: TaskPool,
    mut p: @stack,
) -> Result[(i64, i64), FetchErr] ! Async, Alloc(p) {
    let half = p.remaining() / 2
    let (mut p_left, mut p_right) = p.try_split(half, half)?
    async scope(mut tasks) |s| {
        let a = s.spawn(fetch_left(mut p_left))
        let b = s.spawn(fetch_right(mut p_right))
        s.try_join(a, b).await
    }
}
```

- **Explicit overflow arithmetic**: default `+`, `-`, `*` require overflow freedom in verified functions. Use explicit operators when wrap/saturate/checked semantics are intended:
  - Wrapping: `+%`, `-%`, `*%`
  - Saturating: `+|`, `-|`, `*|`
  - Checked: `+?`, `-?`, `*?`

### Generic methods and standard modules

Declare receiver type parameters on the implementation. A method can introduce additional type parameters of its own.

```trout
struct Slot[T] {
    value: T,
}

impl[T] Slot[T] {
    fn get(self) -> T {
        self.value
    }

    fn put(mut self, value: T) {
        self.value = value
    }
}
```

On a mutable local, `slot.put(value)` supplies the mutable receiver. Pass ordinary mutable arguments explicitly, as in `vec.as_slice(mut p)`. With `use std::collections as coll`, construct a `coll::vector[i64](mut p, capacity)` or `coll::hash_map[Str, i64](mut p, capacity)`, handle `Err(PoolFull)`, then call `vec.push(n)` or `map.get(key)` with inferred types.

| Task | Standard modules and entry points |
| --- | --- |
| Inspect and transform data | `str` has UTF-8 views and cursors, `bytes` has endian reads/writes, and `fmt::Writer` offers bounded writes. Use `slice::fold`, `any`, or `all` for callbacks and `math` for deterministic float and integer helpers. |
| Read or write records | `json::Value` has typed accessors and `json::JsonWriter` writes bounded output. `encoding` handles hex, Base64/Base64url, and CSV rows. `hash` exposes checksums and digests. |
| Build a command-line program | `cli::parse_known` parses supplied arguments, `env` reads process state, and `path` joins or normalizes slash-separated paths. Use `io` for buffered streams and `fs` for file and directory operations. |
| Coordinate and test effects | `net` provides TCP/UDP handles and framed reads. `clock` provides checked durations and virtual sleep. Use `rand` and `testing::check_i64`, `check_pair_i64`, or `check_bytes` in seeded simulations. |

The book includes executable examples with the constructor signatures, error handling, and pool arguments. [Standard Library by Example](../../docs/book/src/standard-library.md)

---

## 3. Deterministic `@stack` Pool Budgeting & Regions

All dynamic memory lives in explicit, region-scoped pools.

- **Local stack pool** (pure, no `! Mem` required): `pool p = StackPool::fixed(4096)`.
- **Caller-supplied stack pool**: take `mut p: @stack`, declare `! Alloc(p)`, and tag pool-backed return types with `@p` (e.g., `Slice[i64] @p`, `Result[Str @p, PoolFull] ! Alloc(p)`, `Box[dyn Spec] @p`).
- **Two allocation styles**:
  - **Fallible (preferred by default)**: `p.try_alloc_slice[T](n, init)?` returns `Result[Slice[T] @p, PoolFull]` and needs no capacity precondition.
  - **Proven infallible**: `p.alloc_slice[T](n, init)` requires `req p.remaining() >= layout_of[T](n)` so the verifier proves zero OOM traps.
- **OS memory reservation**: `StackPool::virtual(...)`, `SlotPool::try_reserve(...)`, `SlicePool::try_reserve(...)`, `ArenaPool::try_reserve(...)`, and `TaskPool::reserve(...)` require `! Mem` (`E0312`).
- **Typed long-lived pools**:
  - `ArenaPool`: bump-allocated indexable pool (`try_push`, `get`, `reset`).
  - `SlicePool`: transactional slices (`mark()`, `try_push_slice(...)`, `rollback_to(mark)`).
  - `SlotPool`: generational handles; handles are path-dependent to their pool instance (`E0215` catches cross-pool indexing statically).

---

## 4. Writing Provable Contracts Without Fighting the Verifier

Each generated obligation has a verdict of `proven`, `refuted` (validated counterexample), or `unknown`. In the generated API, `✓ proven (N)` counts discharged obligations. The CLI displays `checked (0 obligations)` when it generated none for a symbol. For example, inspect `slice::find` for its index and value guarantees. A caller can have zero obligations even when a helper it calls proves a property.

Use `trout verify --strict --json` and read `has_obligations`, `obligation_count`, and the individual `obligations` alongside the symbol's status. Report symbols with and without obligations separately. Strict verification fails on an unknown or refuted obligation. An index bound that a contract-free function cannot prove is reported as `proven (N obligations, K runtime-checked)` (`V0104 index_bounds_runtime_checked`); it traps with code 105 at run time (only for `Slice`, `MutSlice`, `Str` and `Bytes` indexing; fixed arrays and indexes out of range on every path stay `unknown`), and the JSON obligation carries `"runtime_checked": true`.

### Sharing State Between HTTP Requests and Tasks

- `http::Handler::handle` takes `self`. Each connection has its own copy of the handler, so keep shared data in a `std::state::State` field.
- Change it with `self.app.with(|mut app| { ... })`. The closure can't use `.await`. Call `with` again after waiting.
- Copy request text into a longer-lived pool before you store it in the state (`E0323`).
- A method that takes `self` can't assign to its own fields (`E0328`). Take `mut self` if the caller should see the change.

### Contract Rules That Verify Smoothly

1. **Keep preconditions satisfiable (`V0201`)**: contradictory `req` clauses (e.g., `req x > 5 && x < 3`) fail anti-vacuity checks.
2. **Bound inputs to prove overflow freedom (`V0108`)**: if a function computes `a + b` or sums a slice, constrain inputs explicitly (`req x >= -1_000_000 && x <= 1_000_000`, `req xs.len <= 1_000_000`).
3. **Write minimal, inductive loop invariants (`inv`)**:
   - Always include loop bounds (`inv 0 <= i && i <= xs.len`).
   - State the exact relationship preserved on every iteration.
   - Add `dec expr` on `while` loops to prove termination.
   - Add `dec expr` after `req`/`ens` on a recursive function with a contract. It must get smaller, and stay at least 0, in every recursive call (e.g., `dec n` or `dec xs.len - i`).
4. **Use `old(...)` in `ens` for mutated state**: e.g. `ens self.balance == old(self.balance) + amt` or `ens p.remaining() == old(p.remaining())` on error paths.
5. **Keep `ghost fn` and `int`/`real` inside verified specs only**: `@unverified` functions use runtime contract checks and reject ghost/unbounded quantifiers (`V0302`).
6. **Never edit specs or weaken contracts during implementation**: CI checks `trout.lock.spec` (`L0101`–`L0103`) across transitive `spec` + `ghost fn` + `[trust]` closures.

### Verified & Tested Idiomatic Example

```trout
pub struct Counter {
    pub value: i64,
}

impl Counter {
    pub fn add(mut self, delta: i64) -> i64
      req self.value >= 0 && self.value <= 1_000_000
      req delta >= 0 && delta <= 1_000_000
      ens self.value == old(self.value) + delta
      ens ret == self.value && ret >= old(self.value)
    {
        self.value += delta
        self.value
    }
}

pub fn clamp_budget(x: i64, lo: i64, hi: i64) -> i64
  req lo <= hi
  ens ret >= lo && ret <= hi
{
    if x < lo {
        lo
    } else if x > hi {
        hi
    } else {
        x
    }
}

pub fn make_tag(mut p: @stack, prefix: Str, count: i64) -> Result[Str @p, PoolFull] ! Alloc(p) {
    let s1 = fmt::concat(mut p, prefix, "=")?
    let s2 = fmt::concat_u64(mut p, s1, count)?
    Ok(s2)
}

@test
fn test_counter_and_pool() {
    let mut c = Counter { value: 10 }
    assert_eq(c.add(5), 15)
    assert_eq(clamp_budget(200, 0, 100), 100)
    pool p = StackPool::fixed(4096)
    let tag = match make_tag(mut p, "ok", 15) {
        Ok(s) => s,
        Err(_) => "err",
    }
    assert_eq(tag, "ok=15")
}
```

---

## 5. Capability-Safe `trout.toml` & Dependencies

Trout packages have **zero build scripts**, **deterministic Minimal Version Selection (MVS)** via `trout.lock`, and **default-deny ambient capabilities**:

- Dependencies are pure by default. Any ambient effect (`Net`, `FS`, `IO`, `Env`, `Clock`, `Rand`, `Mem`, `Async`, `FFI`) used by a dependency triggers `E0317` unless the root `trout.toml` explicitly grants it via `allow_effects = [...]`.
- A version-only dependency (`name = "1.2.0"`) comes from the signed `trout:public` registry and is accepted only after local checking and verification. Missing grants refuse `trout add`/`trout update` with a review; grant them explicitly with `--allow <pkg>:<Effect>`, `--trust-ffi <pkg>` or `--trust-unverified <pkg>`. Registry diagnostics are `E0170`–`E0179` (see `docs/registry-v0.3.md` §10).
- Transitive dependencies cannot widen capabilities beyond what the root manifest grants.
- Native C FFI (`trusted extern "C"` or `[ffi]` descriptors) and `@unverified` dependency functions require explicit `[trust]` approval in the root `trout.toml` (`L0102`).
- Use `trout add <name> --path <dir>` (or `--git <url> --rev <sha>`), `trout fetch --locked`, and `trout vendor` for offline/air-gapped builds.

---

## 6. Diagnostic Quick-Reference

| Code | Meaning | Direct Fix |
| --- | --- | --- |
| `E0215` | Cross-pool handle/index mismatch | Index each `SlotPool`/`SlicePool` only with handles created from that same pool |
| `E0304` | Overlapping mutable call arguments | Pass disjoint variables/fields or copy scalar values first |
| `E0305` | Shared `mut` pool across concurrent `s.spawn` tasks | Split pool with `p.try_split(...)` before `async scope` |
| `E0310` | Allocating from immutable `p: @stack` | Change parameter to `mut p: @stack` |
| `E0311` | Missing `! Alloc(p)` effect | Add `! Alloc(p)` (or `, Alloc(p)`) to function signature |
| `E0312` | OS memory reservation without `! Mem` | Add `! Mem` or switch to `StackPool::fixed(...)` |
| `E0313` | `Async` used in sync-bounded `[!E: Sync]` generic or contradictory `[!E: Sync + Async]` bound | Use unbounded `[!E]` or `[!E: Async]` for async-capable combinators, or pass a synchronous callback |
| `E0314` | `trusted extern` missing `! FFI` | Declare `! FFI` on the extern signature |
| `E0315` | `.await` or `async scope` without `! Async` | Add `! Async` to function effects |
| `E0316` | Missing system effect or `move` on linear handle | Add required `! Net`/`! FS`/`! IO`/`! Clock`/`! Rand`/`! Env` or pass `move h` |
| `E0317` | Dependency capability denied | Grant minimal `allow_effects` in root `trout.toml` or remove side effect |
| `E0318` | Non-test code references an `@test`/`@sim_test` item, or a `spec` is marked `@test`/`@sim_test` | Move the use into test code or make the item non-test; never mark a spec as test code |
| `E0319` | A callable is defined twice where one definition is picked by name (test code included): two fns or extern fns of one name, an extern and a fn of one name, two members of one type, or two receiverless impl fns called by one path (`S::new` in two `impl S` blocks); or an ambiguous reference: a bare name or path that could mean several receiverless fns or spec declarations | Rename or remove one definition, or name the function by its own path. `S::new` and `T::new` on different types are fine, but a bare `new()` they share is refused |
| `V0403` | A spec with an impl has a function that no non-test impl implements (omitted, or implemented only by test code), or a `pub` impl member is not declared by its spec | Implement every spec function in a non-test impl of the spec; make helpers private. A spec with no impl at all is a declaration and verifies |
| `V0108` | Unproven integer overflow | Add tight `req` bounds or use `+%` / `+|` / `+?` |
| `V0201` | Vacuous precondition | Fix contradictory `req` clauses |
| `V0301` | Verified function calls `@unverified` under `--strict` | Verify the callee or quarantine behind approved `[trust]` |
| `V0302` | Ghost/unbounded contract on `@unverified` fn | Keep `ghost fn`, `int`, `real` on verified specs only |
| `L0101`–`L0103` | Spec lock / `[trust]` / policy drift | Restore approved spec/ghost helpers or update `trout.lock.spec` after review |

## Compiling for WebAssembly

- Use `trout build --bin --target wasm32-unknown-unknown -o library.wasm library.tr` for a host-callable module. Top-level functions export their Trout names, e.g. `add`. Pure computation and printing can link without a sysroot. Supply the target runtime archive for UTF-8, typed pools and virtual pool allocation.
- Pass JavaScript `BigInt` for Wasm `i64`. Bind the `trout` import module for any `print_i64`, `print_f64`, `print_str` or `print_bytes` imports. Read pointers from the instance's exported `memory` during the call. [Runnable example and Node.js host](../../examples/wasm/)
- Use `trout run --target wasm32-wasip1` for commands and `trout test --target wasm32-wasip1 --seed 77 --trace` for deterministic simulations. A linked command can run directly with `wasmtime run --dir=. app.wasm`. Inspect `trout doctor --json` for the linker, runner and installed runtime bundles. [WebAssembly setup](../../docs/cli.md#webassembly)

For a pure library that exports `fn add(a: i64, b: i64) -> i64`, this Node.js ES module calls the stripped export and prints `42`. The linked example supplies all four print callbacks when the module needs them.

```js
import { readFile } from "node:fs/promises";
const { instance } = await WebAssembly.instantiate(await readFile("library.wasm"), {});
console.log(instance.exports.add(19n, 23n).toString());
```

## 7. Pre-Delivery Checklist

Before declaring any Trout change complete, confirm every gate passes:

- [ ] `trout_fmt` (`check: true`) reports `formatted_ok: true`.
- [ ] `trout_check` (`strict: true`) reports `0` diagnostics.
- [ ] Strict verification passes. Report the obligation counts for changed symbols and identify the contract each claimed guarantee comes from.
- [ ] `trout_test` passes all `@test` and `@sim_test` cases with `0` failures.
- [ ] `trout_spec_lock` reports `0` violations against any approved `trout.lock.spec` baseline.
