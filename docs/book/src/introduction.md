# Introduction & Quick Start

Trout is a systems programming language that compiles to native code and WebAssembly. You control how much memory a function can use and declare effects such as printing or reading a file. You can also write rules about the result and ask Trout to prove them before the program runs.

## Install Trout

Install **Clang** for native linking. On macOS it comes with the Xcode Command Line Tools. On Debian or Ubuntu, run `sudo apt-get install clang`. You can use Trout without installing Rust.

On Linux x86-64 or Apple Silicon macOS, install the latest release in your home directory:

```sh
curl -fsSL https://troutlang.com/install.sh | sh
```

Follow the installer’s PATH instruction if it prints one. To install manually, download the [release archive](https://github.com/petal-labs/trout/releases) for Linux x86-64 or macOS Apple Silicon and add its `bin` directory to your `PATH`. If you use Homebrew, run `brew install petal-labs/tap/trout` instead.

```sh
trout --version
trout doctor
```

To target WebAssembly, build the development CLI from source. You can call exported functions from JavaScript or run a WASI command on the same machine. [Build from source](https://github.com/petal-labs/trout/blob/main/CONTRIBUTING.md#build-from-source) · [Running Trout on WebAssembly](./webassembly.md)

## Your first project

```sh
trout new hello_trout
cd hello_trout
trout fmt --check src/main.tr
trout verify --manifest trout.toml
trout test --manifest trout.toml
trout run --manifest trout.toml
trout build --manifest trout.toml --bin --release -o hello_trout
./hello_trout
```

The starter project includes a program in `src/main.tr`, tests, and a project file called `trout.toml`. The program prints `hello_trout:100`.

On the development branch, project commands find the nearest `trout.toml` automatically, so you can type `trout verify`, `trout test`, or `trout run`. Run `trout guide` to browse the offline guide and `trout --help` to see the available templates.

## Try a single file

Save this program as `hello.tr`. The `ens` line is a **contract**. It says the return value (`ret`) of `clamp_percent` must be between 0 and 100, inclusive.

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

The test checks three scores. `trout verify` proves the range holds for every `i64` input. `trout run` prints `score=100`.

```sh
trout fmt --check hello.tr
trout verify hello.tr
trout test hello.tr
trout run hello.tr
trout build --bin --release -o hello hello.tr
```

Next, [write a contract and see what happens when it fails](./formal-verification.md).
