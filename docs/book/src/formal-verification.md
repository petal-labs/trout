# Formal Verification & Contracts

Trout verifies `req` (precondition), `ens` (postcondition), `inv` (loop/struct invariant), and `dec` (termination measure) contracts **before native code generation**.

## Three-Valued Verdicts

Every verification obligation produces one of three strict verdicts:

1. **`proven`**: Discharged by Tier 0 built-in prover or Tier 1 `cvc5 1.3.2` emitting a hole-free Alethe certificate checked locally by zero-dependency `trout-kernel`.
2. **`refuted`**: Violated contract, backed by a concrete counterexample.
3. **`unknown`**: Solver resource limit (`rlimit`) or unsupported theory hit — **never silently accepted** as proven.

## Checking a call

A function can assume its `req` clauses when proving its body. The caller must establish them with the actual arguments, even if the caller has no contracts of its own.

```trout,compile-fail
fn spend(left: i64) -> i64
  req left >= 1
  ens ret >= 0
{
    left - 1
}

fn main() -> i64 ! IO {
    println(spend(0))
    0
}
```

Here `trout verify --strict` proves `spend` and refutes `main` with `V0101`. Add `--json` to see the counterexample `left = 0`. Changing the call to `spend(1)` satisfies the requirement exactly. For a variable argument, a guard such as `if n < 1 { return 0 }` before `spend(n)` can establish the same fact.

## Writing Provable Contracts with `old(...)` and Bounded Loops

State tight input bounds so overflow freedom (`V0108`) and postconditions discharge cleanly without fighting the solver:

```trout
pub struct Ledger {
    pub total: i64,
    pub count: i64,
}

impl Ledger {
    pub fn record(mut self, delta: i64) -> i64
      req self.total >= 0 && self.total <= 1_000_000
      req self.count >= 0 && self.count <= 1_000_000
      req delta >= 1 && delta <= 1_000
      ens self.total == old(self.total) + delta
      ens self.count == old(self.count) + 1
      ens ret == self.total && ret > old(self.total)
    {
        self.total += delta
        self.count += 1
        self.total
    }
}

pub fn abs_bounded(x: i64) -> i64
  req x >= -1_000_000 && x <= 1_000_000
  ens ret >= 0
{
    if x < 0 {
        -x
    } else {
        x
    }
}

pub fn count_down(n: i64) -> i64
  req n >= 0 && n <= 1_000
  ens ret == 0
{
    let mut rem = n
    while rem > 0
      inv rem >= 0
      dec rem
    {
        rem -= 1
    }
    rem
}

@test
fn test_verified_contracts() {
    let mut l = Ledger { total: 10, count: 0 }
    assert_eq(l.record(25), 35)
    assert_eq(l.count, 1)
    assert_eq(abs_bounded(-42), 42)
    assert_eq(count_down(5), 0)
}
```

`@test` and `@sim_test` code is not verified, so only test code may use it: a call, path or method call from any other code (a function body, a `req`/`ens` contract, a `const` initializer or an impl member) to an `@test`/`@sim_test` function or a member of a test impl is rejected with `E0318`. Within the caller's own package, any name, path ending or method access that names a test function or test member is refused. Another package's test items are refused too, whether named by their qualified path or called as a method; a method call is refused when the name belongs to that package's test code and to no non-test method or field. A test name in one package never matches another package's local names. Non-test builds (`trout build`, `trout run`) do not contain test code at all, so a reference the check could miss fails to compile instead of running unverified code. Test code may call any code. A `spec` is a contract, never test code: `@test`/`@sim_test` on a `spec` is rejected with `E0318`, and a spec's attributes are part of its spec-lock closure.

## Anti-Vacuity (`V0201`) & Transitive Spec Locks (`trout.lock.spec`)

Contradictory preconditions cannot cheat the verifier into proving arbitrary postconditions:

```trout,compile-fail
pub fn vacuous_contract(x: i64) -> i64
  req x > 10 && x < 5
  ens ret == 999
{
    0
}
```

To prevent silent contract weakening across PRs or agent edits, lock the full transitive closure of `spec`, `ghost fn`, `[trust]`, and verifier policy into `trout.lock.spec` and enforce it in CI:

```bash
trout spec lock --manifest trout.toml -o trout.lock.spec
trout verify --lock-baseline trout.lock.spec --manifest trout.toml
```

An impl of a spec is always verified against the spec's contract, never against its own signature. Every function a spec declares must be implemented by a non-test impl of it: a spec function that no impl implements (the impl omitted, renamed, deleted or marked `@test`, or the spec has no impl at all) is reported unproven, as is a `pub` impl member that the spec does not declare (`V0403`). A private impl member is a helper and is verified against its own contract. There is no interface-only spec: a spec with no implementation does not verify. A member of an impl of a spec for a named type is reported as `<Type as Spec>::name` (for example `<LinearScorer as Scorer>::score`), so each implementing type has its own verdict and its own cached proof.
