# Portable package inputs

Use the same dependency versions, root permissions and verifier policy when
comparing a checkout on Linux, macOS and Windows x64 MSVC. A native path
identifies a file on one machine. A lock entry names a package relative to
the workspace and uses `/` separators.

## Paths and trust

- Package entry points, workspace members and module approvals accept both
  separator styles, repeated separators and `.` segments. Write `\\` for a
  backslash in quoted manifest strings. These paths are relative and cannot
  traverse parents. A path dependency can refer to a sibling via `..`.
- A file approval in `[trust].modules` names the actual source relative to
  the root manifest. The resolver checks canonical identity and containment.
  Approval of a sibling file does not authorize another file's externs.
  Use `[trust].ffi`, `[trust].unverified` or `[trust].packages` for explicit
  package grants. Signing a release never grants these permissions.
- Local paths retain the filesystem's case behavior. Keep portable names
  distinct even under case folding. Ambiguous components, non-UTF-8 source
  paths, directory links and Windows junctions in package source trees fail
  with `E0164`. Invalid manifest fields fail with `E0149`. Native roots may
  use drive letters or UNC shares. A dependency on a different drive or
  share cannot be represented by a relative lock path.
- Archive entries still use the stricter [registry rules](registry-v0.3.md).
  Extraction requires an empty directory and refuses redirected destinations.

## Which bytes are locked

Local workspace and path packages canonicalize CRLF to LF when hashing
UTF-8 Trout and manifest text. Relative path fields in manifests also
canonicalize separators and dot segments. The formatter emits LF and leaves
string escapes intact. Git checkouts disable automatic CRLF conversion.
Git pins, signed release trees, archive digests and binary data retain
byte-exact checks. A local lock recorded with noncanonical inputs by an older
CLI may need one reviewed refresh with `trout fetch` before using `--locked`.

`trout.lock` keeps its portable v1 dependency arithmetic profile. The
`trout.lock.spec` policy includes target arithmetic, verifier limits and
kernel identity. Select a target explicitly to compare it across hosts.

```sh
trout fetch --offline --manifest trout.toml
trout spec lock --locked --offline --target x86_64-unknown-linux-gnu --manifest apps/client/trout.toml -o trout.lock.spec
```

These commands use the [shared workspace](../ci/fixtures/packages).
The Windows target `x86_64-pc-windows-msvc` uses LLP64 and intentionally
produces a different spec lock from the LP64 target in the example.

## Reproduction and diagnostics

Run from the repository root with stable Rust, Python 3 and Git.

```sh
cargo build --locked -p trout-cli
cargo test --locked -p trout-check --test portable_packages
cargo test --locked -p trout-registry --lib archive::tests
python ci/test_portable_packages.py
```

The [matrix](../.github/workflows/portable-packages.yml) creates fresh LF
and CRLF copies on each host. It checks fixed SHA-256 digests, changes a
contract and a dependency separately, moves the workspace, verifies and
executes a fresh offline vendored build, and runs local signed-feed tests.
The checkout copies are temporary. No remote registry or publisher is used.

The JSON files under `target/portable-packages/` include hashes and raw
wall-clock samples for cold and warm resolution, locked checks, four
concurrent object-cache writers and formatting 256 files. A cold fetch
starts without a cache or lock. A warm fetch reuses both. A separate build
checks for an object cache hit after each writer group. These hosted samples
are diagnostic. Use controlled hardware and the paired comparison policy in
[#244](https://github.com/petal-labs/trout/issues/244) for performance decisions.
