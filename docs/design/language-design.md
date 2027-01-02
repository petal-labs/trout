# Specify observable Trout behavior independently of the compiler

## Decision

A contributor should be able to predict what a Trout program does from the
specification and executable examples alone. Apply this decision whenever a
change affects what a program, caller or tool can observe. Use the proposal
or pull request to record the answers. A separate proposal is optional.

Keep implementation notes separate. Rust debug strings, unspecified map
iteration order, pointer identities, host word widths and Rust type layouts
cannot define Trout behavior. An implementation can choose its own data
structures and optimizations within the specified rules.

## Review checklist

- [ ] **Rule.** Link the exact specification section or proposed addendum.
  State what must happen, what may vary and which results are unspecified.
  If order or identity is observable, define how to determine it.
- [ ] **Examples.** Give a valid input and an invalid or boundary case.
  State the expected value, output, trap or rejection stage, including
  diagnostic code and location where specified.
- [ ] **Consequences.** Describe affected ownership, lifetimes, allocation,
  effects, proof obligations and arithmetic, including overflow. Identify
  target exceptions by triple or profile and spell out layout and ABI units.
- [ ] **Evidence.** Link an executable conformance case or add one. Check
  the public result against the rule on relevant targets and backends.
  For catalog changes, update the [drift checks](../../ci/check_describe_catalog.py).
- [ ] **Compatibility.** Identify affected programs, tools and artifacts.
  For a breaking change, record the version boundary and migration. Preserve
  frozen specifications by documenting new rules in a versioned addendum.

For [attributes](https://github.com/petal-labs/trout/issues/318), show that
inert metadata cannot grant an effect or establish a proof. For
[C bindings](https://github.com/petal-labs/trout/issues/357), give the
accepted signature and a rejected call for each affected ABI.

If observed behavior conflicts with the spec, reduce the discrepancy to
a small example. Before changing expectations, a maintainer must record
the intended behavior and rationale in the issue or PR. Correct the
implementation or amend the rule, then test the decision. Regenerating
snapshots alone cannot resolve the disagreement.

## Worked reviews

### Two names for one declaration

Under [declaration identity](../spec-module-namespaces.md#identity-across-the-toolchain),
a public alias changes the path used to reach a declaration. The owner stays
the same. Reject “use the first matching name” because changing file discovery
order could change which declaration a caller sees.

In the [namespace fixture](../../ci/test_namespace_queries.py), both
`left` and `right` define `Client`. The `api` module re-exports
`left::Client` as `First` and `Second`.

- `trout query surface --module demo::api --manifest trout.toml --json`
  must give both aliases the same `declaration_id` and canonical owner
  `demo::left`. The independent `right::Client` has a different identity.
- `trout query declaration --symbol Client --manifest trout.toml --json`
  must exit 1 with [Q0402](../cli.md#querying-resolved-namespaces) on stderr.
  Qualifying the selector as `demo::api::First` resolves it.

This rule is target-independent. Renaming an alias preserves identity,
effects and proof obligations. No migration is needed.

### Target layout when cross-compiling

Reject “a word is the size of a host pointer.” The
[WebAssembly target rules](../spec-v0.3.md#3-webassembly-targets) distinguish
linear-memory pointers from Trout integers. Run `trout describe types --json`
and compare rows in `results.target_word_comparison` by triple.

| Target | `c_pointer_bytes` | `trout_usize_bytes` |
| --- | ---: | ---: |
| `x86_64-unknown-linux-gnu` | 8 | 8 |
| `wasm32-unknown-unknown` | 4 | 8 |
| `wasm32-wasip1` | 4 | 8 |

A Wasm row reporting 8-byte pointers or a 4-byte `usize` fails this check
even on a 64-bit build host. Both Wasm targets use LLVM. The
[backend selection case](../../crates/trout-cli/tests/wasm_build.rs)
requires an explicit Cranelift request to fail before source lookup and
suggest LLVM or omitting the backend flag. Changing the pointer layout
would require an ABI compatibility decision and migration plan.

### Internal refactor

Replacing a lookup table with a faster index needs no language proposal
when callers see the same bindings, ordering, diagnostics and proof results.
Swap the order of the two module imports in the fixture and compare the
declaration IDs and ambiguity diagnostic. If a previously ambiguous name
now resolves, apply the checklist.

## Performance evidence

Use [the shared benchmark policy](https://github.com/petal-labs/trout/issues/224#shared-benchmark-and-regression-policy)
for affected paths. For lookup changes measure cold checks, edit latency and
compiler peak memory. For layout changes also measure build and link time,
stripped size, program runtime and peak memory per target. Confirm equivalent
results before comparing paired runs. Documentation-only changes need no
compiler or runtime benchmark.
