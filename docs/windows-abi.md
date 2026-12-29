# Windows x64 runtime ABI

The native probes exercise the mapping, typed pool and print entry points on
`x86_64-pc-windows-msvc`. From an x64 Visual Studio developer shell with Rust
stable and Python 3.10+ on PATH, run `python ci/test_windows_abi.py` at the
repository root. This build links the same Rust modules directly so it can run
before the Windows host runtime and CLI linker are complete.

All virtual and reserved pools use the existing ownership list. VirtualAlloc
reserves a granularity-aligned range, commits the page-rounded header and
payload and leaves one inaccessible page at each end. The header counts toward
the interior size. Small overruns into page padding may therefore go undetected.
This is separate from probing the OS thread stack. A failed mapping returns
null without publishing a node. Drop runs the handle release hook before
releasing the entire reservation. A failed release traps with code 106.

Console handles receive UTF-16 with replacement for malformed UTF-8. Files and
pipes receive the original bytes and one LF, including embedded NULs for
length-delimited data. Stdout failures exit 1. Trap reporting to stderr is
best effort and preserves the low eight bits of the trap code.

The Windows ABI workflow uploads link maps and raw samples under
`target/windows-abi`. Timings cover a 1 MiB payload, one write per page,
release, 100 pairs of nested mappings and 1 MiB writes to a drained pipe.
Reserve time includes committing the interior and writing the header. Private
usage and peak process commit come from Windows process memory counters.
Two warmups precede 30 samples. Hosted timings are diagnostic. The minimal C
programs check the isolated archive. The full native archive has separate
dead-stripping tests in the Linux and macOS conformance suite.
