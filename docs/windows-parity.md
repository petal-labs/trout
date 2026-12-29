# Windows x64 release checks

The CI workflow runs against the pull request and each push to main. Its
**Windows x64 release gate** requires every Windows matrix job and each
specialized workflow to succeed. It compares six independently generated LF
and CRLF package reports across Windows x64, macOS ARM64 and Linux x64
against the pinned lock digests for each policy. LP64 and LLP64 have
different expected spec locks. Missing or skipped jobs cannot authorize
publication. A tagged release checks the latest successful outcome for that
exact commit on main, including the named gate, before publishing.

## Run locally

Use a fresh LF checkout in an x64 Visual Studio developer PowerShell with the
Windows SDK, LLVM (clang, lld-link), Git for Windows including Bash, Python 3,
CMake and NASM. Allow local symlink creation. Use the stable x64 MSVC Rust
toolchain with rustfmt, Clippy and llvm-tools-preview.

~~~powershell
$env:PYTHONUTF8 = '1'
$env:RUST_MIN_STACK = '16777216'
$env:CARGO_TERM_COLOR = 'never'
$env:PATH += ";$(rustc --print sysroot)/lib/rustlib/x86_64-pc-windows-msvc/bin"
pwsh -NoProfile -File ci/windows.ps1 -RequireFullWorkspace
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo build --locked -p trout-rt-abi -p trout-cli
cargo build --locked -p trout-mir --example parity_reference
python ci/windows_parity.py workspace
python ci/windows_parity.py language
python ci/test_windows_parity.py
~~~

The workspace driver runs `cargo test --workspace --locked --no-fail-fast`
with named test output. It counts passing tests by binary and requires
specific kernel, CLI, backend, network, concurrency, registry and editor
tests. Unix-only APIs such as Unix domain sockets, POSIX signals, file mode
bits and fork-based process fixtures remain on Unix. Native Windows host,
network, ABI, code generation, protocol and package jobs supply additional
coverage, including process handling, FFI, traps and benchmark smoke tests.

Trout-linked Windows executables reserve 8 MiB for the main thread stack.
The OS commits pages on demand. This allows nested optimized regular
expression calls to exceed the default 1 MiB reserve.

The language driver runs strict verification in fresh caches. It checks
positive Tier 0 certificate evidence and the refuted and unsupported
verdicts. The workspace runs the actual kernel rejection tests for invalid
proof steps and weights. Three fixtures compare exit status and both output
streams from MIR, Cranelift, LLVM O3 and LLVM ThinLTO. Every declared
standard-library test must pass in each native mode.

## Diagnose failures

Download the `windows-x64-msvc-*` artifacts for tool versions, test logs,
per-suite counts, proof reports, differential output and simulation traces.
Use `python ci/windows_parity.py replay --seed 2712847316` to repeat the
default simulation. For a generative failure, set `TROUT_FUZZ_SEED` to the
seed printed in the workspace log and `TROUT_FUZZ_CASES=1` before rerunning
the failed Cargo test. Extract each portable package artifact into its own
named directory under `target/lock-reports` and run
`python ci/windows_parity.py locks` to reproduce the aggregate comparison.

Hosted measurements are diagnostics. Review the controlled paired
[benchmark procedure](../benchmarks/README.md) and the results required by
[#254](https://github.com/petal-labs/trout/issues/254) before promoting
Windows support. The gate does not publish assets or change branch rules.
