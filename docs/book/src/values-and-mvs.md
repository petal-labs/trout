# Values, Generics & Mutable Value Semantics

Trout uses **Mutable Value Semantics (MVS)**. There are no raw pointers or borrow-checker lifetimes in surface Trout. Every parameter passes by one of three explicit modes:

- **Default (`in`):** Read-only value.
- **`mut`:** Exclusive mutable projection — callers write `mut` at the call site (`bump(mut counter)` or `acct.deposit(50)`).
- **`move`:** Explicit ownership transfer for linear handles such as sockets and files.

## Structs, Enums, Generics & `match`

Structs and enums carry value semantics. Generics use square brackets (`[T]`) and are statically monomorphized at compile time:

```trout
pub struct Account {
    pub balance: i64,
    pub ops: i64,
}

pub enum TxResult {
    Applied(i64),
    InsufficientFunds,
}

impl Account {
    pub fn deposit(mut self, amount: i64) -> i64
      req self.balance >= 0 && self.balance <= 1_000_000
      req amount >= 1 && amount <= 1_000_000
      ens self.balance == old(self.balance) + amount
      ens self.ops == old(self.ops) + 1
      ens ret == self.balance
    {
        self.balance += amount
        self.ops += 1
        self.balance
    }

    pub fn withdraw(mut self, amount: i64) -> TxResult {
        if amount > self.balance {
            return InsufficientFunds
        }
        self.balance -= amount
        self.ops += 1
        Applied(self.balance)
    }
}

pub fn pick_max[T](a: T, b: T) -> T {
    if a >= b {
        a
    } else {
        b
    }
}

@test
fn test_account_and_generics() {
    let mut acct = Account { balance: 100, ops: 0 }
    assert_eq(acct.deposit(40), 140)
    let after = match acct.withdraw(50) {
        Applied(v) => v,
        InsufficientFunds => -1,
    }
    assert_eq(after, 90)
    assert_eq(acct.ops, 2)
    assert_eq(pick_max[i64](12, 34), 34)
}
```

## Choosing code at run time

You can pass a function to another function, but you can't store one in a struct or a list. To keep a table of commands, describe what they have in common in a `spec`, and store each one as a `Box[dyn Spec]`:

```trout
pub spec Command {
    fn run(self, n: i64) -> i64
}

pub struct Scale {
    pub by: i64,
}

pub struct Add {
    pub by: i64,
}

impl Command for Scale {
    pub fn run(self, n: i64) -> i64 {
        n *| self.by
    }
}

impl Command for Add {
    pub fn run(self, n: i64) -> i64 {
        n +| self.by
    }
}

@test
fn test_command_table() {
    pool p = StackPool::fixed(256)
    let double = p.alloc_box[dyn Command](Scale { by: 2 })
    let add = p.alloc_box[dyn Command](Add { by: 5 })
    let table: Slice[Box[dyn Command]] = [double, add]
    assert_eq(table[0].run(10), 20)
    assert_eq(table[1].run(10), 15)
}
```

If the type is known when you compile, use a type parameter instead. It also reaches functions without `self`, such as `A::default_size()` below:

```trout
pub spec Sized {
    fn default_size() -> i64
}

pub struct Small {
}

pub struct Large {
}

impl Sized for Small {
    pub fn default_size() -> i64 {
        16
    }
}

impl Sized for Large {
    pub fn default_size() -> i64 {
        4096
    }
}

pub fn pages[A: Sized](count: i64) -> i64 {
    A::default_size() *| count
}

@test
fn test_type_parameter() {
    assert_eq(pages[Small](2), 32)
    assert_eq(pages[Large](2), 8192)
}
```

## Explicit Overflow Arithmetic

Default `+`, `-`, and `*` require overflow freedom. When wrapping, saturating, or checked behavior is intended, spell the overflow mode explicitly:

- Wrapping: `+%`, `-%`, `*%`
- Saturating: `+|`, `-|`, `*|`
- Checked: `+?`, `-?`, `*?`

```trout
pub fn mix_hash(seed: u64, value: u64) -> u64 {
    seed *% 1099511628211 +% value
}

@test
fn test_explicit_overflow_ops() {
    let h = mix_hash(2166136261, 42)
    assert(h != 0)
    let sat = 100 +| 50
    assert_eq(sat, 150)
}
```

## Call-Site Disjointness (`E0304`)

Passing overlapping paths when either argument is `mut` is a compile-time error:

```trout,compile-fail
fn add_into(mut dst: i64, src: i64) {
    dst += src
}

fn bad_alias() {
    let mut x = 10
    add_into(mut x, x)
}
```
