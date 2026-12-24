<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/leaping-trout-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="docs/assets/leaping-trout.png">
    <img src="docs/assets/leaping-trout.png" alt="Leaping Trout logo" width="240">
  </picture>
</p>

# Trout

[![CI](https://github.com/petal-labs/trout/actions/workflows/ci.yml/badge.svg)](https://github.com/petal-labs/trout/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/petal-labs/trout)](https://github.com/petal-labs/trout/releases/latest)
[![License](https://img.shields.io/badge/license-Apache--2.0%20OR%20MIT-blue.svg)](Cargo.toml)

**Trout** is a systems programming language that lets you write rules for your code and check them before it runs. When you or an AI coding agent rewrite a function, Trout can check that it still keeps its promises.

Trout compiles to native code and WebAssembly, uses explicit memory pools without a garbage collector, and shows effects like file and network access in function signatures.

## Quick start

Install [Clang](docs/book/src/introduction.md#install-trout), then get Trout from [GitHub Releases](https://github.com/petal-labs/trout/releases), [build from source](CONTRIBUTING.md#build-from-source), or use Homebrew on macOS (Apple Silicon) or Linux (x86-64).

```sh
brew install petal-labs/tap/trout
trout doctor
```

## Check a rule with `spec`

Suppose you spend credits one at a time. Can your balance ever go below zero? Save this as `budget.tr`.

```trout
spec Budget {
    pub fn spend(left: i64) -> i64
      req left >= 1
      ens ret >= 0
}

impl Budget {
    pub fn spend(left: i64) -> i64 {
        left - 1
    }
}

@test
fn balance_stays_nonnegative() {
    assert(Budget::spend(10) >= 0)
}
```

The `spec` block states the function's rules, called its **contract**. The `impl` block contains the code that must follow them.

- `req left >= 1` requires the caller to start with at least one credit.
- `ens ret >= 0` ensures the returned balance (`ret`) is zero or more.

```sh
trout test budget.tr
trout verify budget.tr
```

The test checks one starting balance, `10`. When you see `Budget::spend -> proven`, Trout has proved the balance stays nonnegative for **every** input allowed by `req`.

Change `left - 1` to `left - 2` and run `trout verify budget.tr` again. Ten credits would still leave eight. Trout reports `refuted` because starting with just `1` would leave `-1`.

### Where Alethe fits in

You write the rules in Trout. **Alethe** is the format Trout uses to record how it proved them. Trout generates and checks the proof steps automatically. When a library includes a `.alethe` file, `trout verify` can check those steps on your machine without having to find the proof again.

The built-in verifier handles this example. Learn how to [share proofs](docs/book/src/formal-verification.md#share-a-proof-with-a-package), [lock a spec](docs/book/src/formal-verification.md#catch-changes-to-a-spec), or [use the optional `cvc5` solver](docs/book/src/formal-verification.md#what-alethe-does).

## Start a project

```sh
trout new hello
cd hello
trout verify --manifest trout.toml
trout test --manifest trout.toml
trout run --manifest trout.toml
```

The starter program prints `hello:100`.

## Examples

Explore [single-file programs](examples/runnable/) or try a starter app. [tgrep](examples/apps/tgrep/) searches files, [tjson](examples/apps/tjson/) filters JSON logs, [imgfilter](examples/apps/imgfilter/) processes images, and [sim_client](examples/apps/sim_client/) reproduces network failures with a fixed seed.

With a [development build](CONTRIBUTING.md#build-from-source), you can call a Trout function from Node.js or a browser (`wasm32-unknown-unknown`) or run a command with WASI Preview 1 (`wasm32-wasip1`). The same example runs both ways. [Run the WebAssembly examples](examples/wasm/)

## Documentation

- [Trout by Example](docs/book/src/SUMMARY.md) · [Standard library](docs/standard-library.md) · [CLI reference](docs/cli.md)
- [Editors and coding agents](docs/book/src/editor-and-agents.md) · [Agent skill](skills/trout/SKILL.md)
- [Language specification v0.1](docs/spec-v0.1.md) · [v0.2 additions](docs/spec-v0.2.md) · [v0.3 draft](docs/spec-v0.3.md)
- [Contributing and compiler architecture](CONTRIBUTING.md) · [Changelog](CHANGELOG.md)

## License

Choose either [Apache 2.0](https://www.apache.org/licenses/LICENSE-2.0) or [MIT](https://opensource.org/licenses/MIT).
