# Introduction & Quick Start

**Trout** is an agentic-first, zero-GC systems programming language built for both humans and AI coding agents. Every Trout program combines:

- **Mutable Value Semantics (MVS):** No garbage collector and no reference lifetimes.
- **Explicit deterministic pools (`@stack`):** Caller-budgeted memory with zero hidden heap allocations.
- **Explicit algebraic effects (`! ...`):** Pure and deterministic by default; I/O, networking, filesystem, and OS memory are visible in every signature.
- **Unforgeable formal contracts (`req`/`ens`/`inv`/`dec`):** Proved before codegen and checked by a zero-dependency proof kernel (`trout-kernel`).

## Checking Your Environment

After installing `trout` (via Homebrew `brew install petal-labs/tap/trout` or a GitHub release archive), verify your toolchain and install the pinned Tier 1 SMT solver (`cvc5 1.3.2`):

```bash
trout --version
trout doctor
trout setup cvc5
trout doctor --require-cvc5
```

`trout setup cvc5` downloads the official pinned `cvc5 1.3.2` binary for Linux `x86_64` or macOS `arm64`, verifies its SHA-256 digest in-process, and installs it into `~/.trout/bin/cvc5`, where `trout` discovers it automatically.

## Your First Verified Program

Scaffold a project with `trout new hello_trout`, or place the following program in `hello.tr`. Every Trout code block in this book is format-checked, formally verified, and executed in CI:

```trout
use std::fmt

pub fn clamp_percent(x: i64) -> i64
  ens ret >= 0 && ret <= 100
{
    if x < 0 {
        0
    } else if x > 100 {
        100
    } else {
        x
    }
}

@test
fn test_clamp_percent() {
    assert_eq(clamp_percent(-10), 0)
    assert_eq(clamp_percent(42), 42)
    assert_eq(clamp_percent(150), 100)
}

pub fn main() -> i64 ! IO {
    pool p = StackPool::fixed(256)
    let score = clamp_percent(120)
    let msg = match fmt::concat_u64(mut p, "score=", score) {
        Ok(s) => s,
        Err(_) => "pool full",
    }
    println(msg)
    0
}
```

Run the complete edit-verify-test-build loop:

```bash
trout fmt --check hello.tr
trout verify hello.tr
trout test hello.tr
trout run hello.tr
trout build --bin --release --lto=thin -o hello hello.tr
```
