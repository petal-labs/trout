# Introduction & Quick Start

**Trout** is an agentic-first, zero-GC systems programming language built for both humans and AI coding agents. Every Trout program combines:

- **Mutable Value Semantics (MVS):** No garbage collector and no reference lifetimes.
- **Explicit deterministic pools (`@stack`):** Caller-budgeted memory with zero hidden heap allocations.
- **Explicit algebraic effects (`! ...`):** Pure and deterministic by default; I/O, networking, filesystem, and OS memory are visible in every signature.
- **Unforgeable formal contracts (`req`/`ens`/`inv`/`dec`):** Proved before codegen and checked by a zero-dependency proof kernel (`trout-kernel`).

## Checking Your Environment

No Rust toolchain is required to install and use Trout — only **Clang** (for native linking, LLVM `-O3`, and ThinLTO; preinstalled with Xcode Command Line Tools on macOS, `sudo apt-get install clang` on Linux).

Install `trout` via Homebrew (`brew install petal-labs/tap/trout`) or a self-contained GitHub Release archive, then verify your toolchain:

```bash
trout --version
trout doctor
trout guide
```

To enable live Tier 1 SMT proof certificates for richer theories, optionally install the pinned `cvc5 1.3.2` solver in one command:

```bash
trout setup cvc5
trout doctor --require-cvc5
```

`trout setup cvc5` downloads the official pinned `cvc5 1.3.2` binary for Linux `x86_64` or macOS `arm64`, verifies its SHA-256 digest in-process, and installs it into `~/.trout/bin/cvc5`, where `trout` discovers it automatically.

## Your First Verified Project

Scaffold a project with `trout new` (`--template default|cli|lib|async-net`):

```bash
trout new hello_trout
cd hello_trout
trout fmt --check
trout verify
trout test
trout run
trout build --bin --release --lto=thin -o hello_trout
./hello_trout
```

Every workspace command (`fmt`, `check`, `verify`, `test`, `run`, `build`, `doc`, `bench`, `spec lock`, `query`) automatically walks upward from your current directory to discover the nearest `trout.toml`. Explicit `--manifest <path>` and explicit `.tr` file paths remain supported everywhere.

You can also run a standalone `.tr` file directly. Every Trout code block in this book is format-checked, formally verified, and executed in CI:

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

Run the single-file edit-verify-test-build loop on `hello.tr`:

```bash
trout fmt --check hello.tr
trout verify hello.tr
trout test hello.tr
trout run hello.tr
trout build --bin --release --lto=thin -o hello hello.tr
```
