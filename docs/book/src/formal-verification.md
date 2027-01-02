# Contracts, specs, and Alethe proofs

A **contract** is a rule you write for a function. A test checks a particular input. A proof shows that the rule holds for every input the contract allows.

## Write your first contract

Suppose you spend one credit at a time. You need at least one credit to start, and the balance must never go below zero. Save this as `spend.tr`.

```trout
pub fn spend(left: i64) -> i64
  req left >= 1
  ens ret >= 0
{
    left - 1
}

pub fn main() -> i64 ! IO {
    println(spend(10))
    0
}
```

Read `req` as **requires**. The caller must supply a balance of at least one. Read `ens` as **ensures**. Given that starting balance, `spend` must return zero or more. `ret` stands for the return value.

```sh
trout verify spend.tr
trout run spend.tr
```

Look for `proven` next to both `spend` and `main`. Trout checks that subtracting one keeps the balance nonnegative and that `10` satisfies the requirement. Running the program prints `9`.

### Try breaking each rule

Make one change at a time and rerun `trout verify spend.tr`. Add `--json` to see the values that triggered a failure.

| Change | What Trout finds | How to fix it |
| --- | --- | --- |
| Call `spend(0)` in `main` | `main` violates `req` (`V0101`). Zero credits cannot cover the cost. | Check the balance before calling `spend`. |
| Return `left - 2` in `spend` | `spend` violates `ens` (`V0104`). With `left = 1` the result is `-1`. | Restore `left - 1`. |

A proof covers exactly the rule you wrote. Returning `0` for every balance would also satisfy `ens ret >= 0`. To guarantee that exactly one credit was spent, add a second line, `ens ret == left - 1`.

## Separate the rules from the code with `spec`

Keep the rules on the function when you want to read everything together. Use a `spec` block to review the rules separately and keep them fixed as the implementation changes.

Save the following as `budget.tr`. The `spec` declares the function and its contract. The matching `impl` supplies the body.

```trout
spec Budget {
    pub fn spend(left: i64) -> i64
      req left >= 1
      ens ret >= 0
      ens ret == left - 1
}

impl Budget {
    pub fn spend(left: i64) -> i64 {
        left - 1
    }
}

pub fn main() -> i64 ! IO {
    println(Budget::spend(1))
    0
}
```

Run `trout verify budget.tr`. Look for two results. `Budget::spend -> proven` means the implementation keeps both promises when the balance is at least one. `main -> proven` means the caller supplies enough credit.

Change the call to `Budget::spend(0)` and verify again. Trout still proves `Budget::spend`, but reports `V0101` in `main` because zero breaks `req left >= 1`. Restore the argument to `1` before continuing.

You can also put the `spec` and `impl` blocks in separate files and pass both paths to `trout verify`. The [prefix sums example](https://github.com/petal-labs/trout/tree/main/examples/prefix_sums) does this.

An impl of a spec is always verified against the spec's contract, never against its own signature. Once a spec has an impl, every function it declares must be implemented by a non-test impl of it: a spec function that an impl omits, or that only test code implements (a `@test` impl or member), is reported unproven, as is a `pub` impl member that the spec does not declare (`V0403`). A private impl member is a helper and is verified against its own contract. A spec with no impl at all is a declaration, as in an interface-only file: it verifies, and calls through it must still meet its `req`. A build cannot call a declaration: a call, or a function value, that names a spec function no impl defines fails to compile. That covers the spec's path and any bare or partial name that would reach a function of the same name outside the spec's impls, such as a renamed or `@unverified` impl. A member of an impl of a spec for a named type is reported as `Type::Spec::name` (for example `LinearScorer::Scorer::score`), so each implementing type has its own verdict and its own cached proof. The trust audit and a release record's `unverified` list use the same name. A call still names the spec, as in `Scorer::score`, and gets the spec's contract.

## Read verification results

Trout calls each claim it needs to check an **obligation**. A function may have several, including checks on calls it makes.

| Result | Meaning |
| --- | --- |
| `proven` | Trout proved the generated obligations. |
| `proven (N obligations, K runtime-checked)` | Trout proved the other obligations. In a function with no `req`, `ens` or loop `inv`/`dec`, K index bounds it could not prove are checked while the program runs and trap with code 105. `trout run` and `trout build` proceed. This applies only to indexing a `Slice`, `MutSlice`, `Str` or `Bytes`; an index into a fixed-size array stays `unknown`, and so does an index that is out of range on every path. |
| `refuted` | Trout found a concrete example that breaks a rule. Check the reported values and the code that produced them. |
| `unknown` | Trout could neither prove the claim nor confirm a counterexample. Check the reason, such as a resource limit or an unsupported operation. |
| `checked (0 obligations)` | Trout generated no claims to prove for this function. This line gives no proof of its behavior. |

`trout verify` fails on `refuted` or `unknown`. Below each claim without a proof it prints the source line, and for an `unknown` the expression it can't reason about. Use `trout verify --json spend.tr` to inspect each function's `obligations` list.

## What Alethe does

For `spend`, a negative result would mean `left - 1 < 0`, so `left` would be less than one. That contradicts `req left >= 1`. That's the proof in words.

**Alethe** is a format for recording those steps so a program can check them. Trout creates this record, called a **proof certificate**, for you. Its proof checker, `trout-kernel`, checks the steps locally and rejects incomplete or invalid proofs.

Trout proves the examples above with its built-in verifier. It handles linear arithmetic over integers. For each proof it writes a certificate in Alethe, and `trout-kernel` checks that certificate before Trout reports `proven`. If the kernel rejects a certificate, the obligation is not proven.

Trout does not use an external solver. If it cannot prove an obligation and cannot confirm a counterexample, it reports `unknown`.

A package's `proofs/` folder is ignored. Trout verifies every dependency's functions itself.

With `--json`, `package_counts` shows for each package how many obligations were proven, refuted, unknown or trust-exempt.

## Catch changes to a spec

Imagine someone changes both the code and the contract to spend two credits. The new code could pass verification against the new rules. A **spec lock** lets you check whether the rules themselves changed. Use a named `spec` for rules you want to lock. Inline rules on ordinary functions don't get their own lock entries.

Save the approved version once, then compare future edits against it.

```sh
trout spec lock budget.tr -o trout.lock.spec
trout verify --lock-baseline trout.lock.spec budget.tr
```

Try deleting `ens ret == left - 1` and run only the second command again. The shorter contract still holds, but Trout reports `L0101` because `Budget` changed.

For a project, use `--manifest trout.toml` in place of `budget.tr`. The lock covers named specs, the types, constants and proof helpers they rely on, trust settings, and verifier policy. In CI, pass a copy of `trout.lock.spec` from the approved revision to `--lock-baseline`. Regenerating it from the proposed edits would hide the change.

## Build on another contract

A caller can use the contract of what it calls. Here `quote` needs to know only that a price is between 0 and 500:

```trout
pub spec Pricing {
    fn price(self, units: i64) -> i64
      req units >= 1
      ens ret >= 0
      ens ret <= 500
}

pub struct Flat {
    pub fee: i64,
}

impl Pricing for Flat {
    pub fn price(self, units: i64) -> i64 {
        if self.fee < 0 || self.fee > 500 {
            500
        } else {
            self.fee
        }
    }
}

pub fn quote[P: Pricing](plan: P) -> i64
  ens ret >= 20
  ens ret <= 520
{
    plan.price(3) + 20
}

@test
fn test_quote() {
    assert_eq(quote(Flat { fee: 100 }), 120)
}
```

This works for functions and methods, for a type parameter such as `P`, and for `Box[dyn Pricing]`. With a type parameter or `dyn`, Trout uses the contract in the `spec`, and only when every implementation is verified.

## State changes and loops

Use `old(expr)` in an `ens` clause to refer to a value at function entry. In `Ledger.record`, this lets you say how much the total changed. The input bounds keep the arithmetic within the range of `i64`.

In `count_down`, `inv` states what stays true on every iteration. The `dec` expression gets smaller each time, which lets Trout prove the loop ends.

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

## Recursion

A recursive function can use its own contract, as long as the recursion ends. Add `dec` with a value that gets smaller in every recursive call and never goes below zero:

```trout
pub fn steps(n: i64) -> i64
  req n >= 0 && n <= 1_000
  ens ret == n
  dec n
{
    if n == 0 {
        0
    } else {
        steps(n - 1) + 1
    }
}

@test
fn test_steps() {
    assert_eq(steps(5), 5)
}
```

Without `dec`, Trout reports `steps` as `unknown` and names the recursive call. If two functions call each other, both need a `dec`, and each call must lower the value. To walk through a slice with an index `i`, use `dec xs.len - i`.

## Test code is not verified

`@test` and `@sim_test` code is not verified, so only test code may use it: a call, path or method call from any other code (a function body, a `req`/`ens` contract, a `const` initializer or an impl member) to an `@test`/`@sim_test` function or a member of a test impl is rejected with `E0318`. Within the caller's own package, any name, path ending or method access that names a test function or test member is refused. Another package's test items are refused too, whether named by their qualified path or called as a method; a method call is refused when the name belongs to that package's test code and to no non-test method or field. A test name in one package never matches another package's local names. Non-test builds (`trout build`, `trout run`) do not contain test code at all, so a reference the check could miss fails to compile instead of running unverified code. Test code may call any code. A `spec` is a contract, never test code: `@test`/`@sim_test` on a `spec` is rejected with `E0318`, and a spec's attributes are part of its spec-lock closure.

## Check that a valid input exists

No number can be both greater than ten and less than five. Trout rejects these contradictory requirements with `V0201` because there is no input on which to check the promise.

```trout,compile-fail
pub fn vacuous_contract(x: i64) -> i64
  req x > 10 && x < 5
  ens ret == 999
{
    0
}
```
