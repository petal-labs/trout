# Explicit Effects & Capabilities

Functions in Trout are **pure and deterministic by default**. Any side effect must appear explicitly in the signature after `!`:

| Effect | Capability Granted |
| :--- | :--- |
| `! Alloc(p)` | Mutates caller's stack pool `mut p: @stack` |
| `! Mem` | Reserves OS memory (`StackPool::virtual`, `SlotPool::try_reserve`, `TaskPool::reserve`) |
| `! IO` | Process stdout / stderr / stdin streams (`println`, `std::io`) |
| `! FS` | Filesystem operations (`std::fs`) |
| `! Net` | TCP / UDP sockets (`std::net`) |
| `! Clock` | Wall/virtual clock reads and timers (`std::clock`) |
| `! Rand` | Seeded / host random bytes (`std::rand`) |
| `! Env` | Process arguments, environment variables, working directory (`std::env`) |
| `! Async` | Stackless coroutine suspension (`.await`, `async scope`) |
| `! FFI` | Quarantined `trusted extern "C"` calls (also requires `[trust]` approval) |

## Pure vs. Effectful Functions

```trout
use std::fmt

// Pure function: zero side effects, guaranteed deterministic
pub fn total_cents(unit_price: i64, qty: i64) -> i64
  req unit_price >= 0 && unit_price <= 10_000
  req qty >= 0 && qty <= 1_000
  ens ret >= 0
{
    unit_price * qty
}

// Explicit `! Alloc(p)` effect: allocates only in caller's pool `p`
pub fn render_receipt(mut p: @stack, cents: i64) -> Result[Str @p, PoolFull] ! Alloc(p) {
    fmt::concat_u64(mut p, "cents=", cents)
}

// Explicit `! IO` effect: permitted to write to stdout
pub fn main() -> i64 ! IO {
    pool p = StackPool::fixed(256)
    let amount = total_cents(250, 4)
    let line = match render_receipt(mut p, amount) {
        Ok(s) => s,
        Err(_) => "err",
    }
    println(line)
    0
}
```

## Static Rejection of Undeclared Effects (`E0311`, `E0316`)

Omitting `! Alloc(p)` or `! IO` is caught statically by `trout check` (and offered as a one-click quick-fix in `trout lsp`):

```trout,compile-fail
fn missing_alloc(mut p: @stack) -> Result[Slice[i64] @p, PoolFull] {
    p.try_alloc_slice[i64](4, 0)
}
```
