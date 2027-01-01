# Capability-Gated Packages & Workspaces

## File modules and imports

The manifest’s entry file is the package root. In [the project demo](../../../examples/project_demo/src/main.tr), `use ledger::Account` brings the type from `src/ledger.tr` into scope, and `use math` lets the entry call `math::gcd`. Both items are declared `pub(package)`, so another file in the package can use them. A dependency needs a `pub` declaration. A declaration with no visibility modifier belongs to its file module, including its paired `.spec.tr`.

Nested paths start at the entry file’s directory. For example, `use a::b` selects `a/b.tr` or `a/b/mod.tr`. Providing both files gives the module two owners and fails the check. Two modules can each define a function with the same name. Import them under separate aliases to call both in one file. A library can give consumers a stable name with `pub use`; if the defining file moves, update that binding.

From the repository root, check the demo either through its manifest or through its loose entry. Both commands discover its imports.

```sh
trout check --manifest examples/project_demo/trout.toml
trout check examples/project_demo/src/main.tr
```

[File module rules](../../spec-module-namespaces.md) · [Inspect public declarations](../../cli.md#querying-resolved-namespaces)

## Package capabilities

Trout's package manager (`trout add`, `remove`, `update`, `fetch`, `vendor`, `trout.toml`, `trout.lock`) is designed around supply-chain safety and reproducibility:

- **Zero build scripts (`E0163`):** Packages cannot execute arbitrary install or compile-time scripts.
- **Registry dependencies (`E0170`–`E0179`):** A version-only dependency (`foo = "1.2.0"`) comes from the public registry, `trout:public`. The optional `registry` key may only name `trout:public`; any other id is refused with `E0170`. `E0171` refuses a `trout.lock` registry entry (`source = "registry+<id>"`) whose `record_sha256` or `archive_sha256` is missing or not 64 lowercase hex characters. `E0172` refuses a `trout.lock` whose `version` is newer than this trout reads (it reads 1 and 2 and always writes 2). Registry versions resolve with minimal version selection; a yanked version is never newly selected, but a lock on it keeps working. `E0173` refuses a requirement that only yanked versions match. `E0174` refuses a package name that is required both from a registry and from a path or git source, showing the dependency path to each. `E0175` refuses a resolved registry release whose registry id, `record_sha256` or `archive_sha256` differs from `trout.lock`, naming the package and the field. `E0176` refuses a registry package whose source declares different `effects`, `ffi` or `@unverified` functions than its signed release record, naming the package, the field, and both values; every command that loads a workspace checks this. `trout add`, `trout update` and `trout fetch` accept a new or changed registry package only after the local verifier proves every obligation of its code; `E0177` refuses one with an `unknown` or `refuted` obligation, naming the package, module, symbol and obligation, or one that makes an `@test`/`@sim_test` item `pub` (private test code needs no proof, since `E0318` keeps non-test code from using it). On any failure these commands leave `trout.toml` and `trout.lock` unchanged; both are written only at the end of a successful run, by atomic replace. Before any archive is downloaded, `trout add` and `trout update` compare the `effects`, `ffi` and `@unverified` functions the selected registry packages' signed records declare with the root manifest's grants; `E0179` refuses a graph that needs a grant the root does not hold and prints a review: every registry package with its surface and its publisher-claimed proof counts (shown, never used), each missing grant with the dependency path from the root, and an exact `re-run with:` line (`--json` gives the same review). When the edited manifest is a workspace member, the review instead names the root manifest that must hold the grants. Record text in the review is escaped, and a release record whose `ffi` or `unverified` entries are not plain library or symbol names (1 to 256 ASCII characters of `A-Z a-z 0-9 _ . : + -`) is refused. The flags `--allow <pkg>:<Effect>`, `--trust-ffi <pkg>` and `--trust-unverified <pkg>` (each repeatable, only on `trout add` and `trout update`) write exactly those grants: an effect for a dependency the root names goes into its `allow_effects`, for any other package into `[capabilities] <pkg>`, and trust into `[trust].ffi` or `[trust].unverified`. The flags must cover every missing grant; a partial grant, a flag naming a package outside the graph, or an unknown effect is refused and nothing is written.
- **Deterministic Minimal Version Selection (MVS):** `trout fetch` selects the highest minimum compatible SemVer pin without silently jumping to newer major/minor versions unless you explicitly run `trout update`.
- **Default-deny ambient capabilities (`E0317`):** Dependencies are pure (`+ Alloc`) by default. Any ambient effect (`Net`, `FS`, `IO`, `Env`, `Clock`, `Rand`, `Mem`, `Async`, `FFI`) requires an explicit grant in the root `trout.toml` via `allow_effects = [...]` or `[capabilities]`.
- **Transitive FFI & `@unverified` quarantine (`L0102`):** Any dependency using `trusted extern "C"`, `[ffi.<name>]`, or `@unverified` requires explicit root `[trust]` approval, surfaced in `trout query trust-audit` and locked in `trout.lock.spec`.
- **No shared proofs.** A dependency's `proofs/` folder is ignored. Trout verifies every dependency's functions itself, and registry packages are accepted by local verification alone.
- **Test items (`E0318`):** Non-test code may not reference an `@test` or `@sim_test` item, and non-test builds and verification strip test items. A registry package may ship tests, but not `pub` ones (`E0177`).
- **Duplicate definitions (`E0319`):** A callable is defined once wherever a call or a verdict picks one definition by name, test code included, so callers are always verified against the definition the build runs. Refused: two top-level functions or two `trusted extern` functions of one name, an extern sharing a name with a function, two methods of one type, a method and a receiverless function of one type, and two receiverless functions called by one path (two `impl S` blocks each with `new`, or two impls of one spec each with `new`). Receiverless functions of one name on different types (`S::new`, `T::new`), or next to a top-level function of that name, are distinct and accepted, in one package or across packages. A bare name means the top-level function of that name if there is one, else its only receiverless function or spec declaration (a spec and its impl count as one). A path such as `S::new` means the one function it spells, and a qualifier that names none of them falls back to a top-level function of that name. A reference that could mean several functions is refused as ambiguous (`new()` beside `S::new` and `T::new`, or `f()` when two specs declare `f`). This applies to calls and to functions passed as values. The checker, the build and the verifier share this rule, so a reference always means the same function to all three. The message names the duplicated function and its package.
- **Registry vendor and offline builds:** `trout vendor` writes registry packages only as signed metadata and archives, in feed layout under `vendor/registry/trout-public/`, never as plain source copies. `vendor/vendor.toml` records each registry package's `registry_id`, `record_sha256` and `archive_sha256`; these pins act as the lock when `trout.lock` has no entry, and a pin that disagrees with `trout.lock` is refused (`L0201`). The new `vendor/` is staged under `target/` (a `target` that is a symlink or not a directory is refused with `E0150`), and a failed vendor leaves `trout.lock` and `vendor/` unchanged. With `--offline`, the vendored feed is verified from the embedded trust anchor and imported, the network is never used, and the run prints `revocations as of root <n> (expires <date>)`: a revocation published after that root is not seen until the next online run.
- **Package names (`E0149`):** Package names and dependency aliases are 1 to 64 lowercase ASCII letters, digits, `-` and `_`, starting with a letter or digit, not ending with `-` or `_`, and without `--`. `trout new` and `trout init` refuse a directory name that breaks this rule and suggest a valid one.

The full consumer behavior (resolution, acceptance by command, compared record fields, the cache layout, offline revocation and every code) is specified in the [registry protocol, §10](https://github.com/petal-labs/trout/blob/main/docs/registry-v0.3.md#10-consuming-packages).

## Example `trout.toml`

```toml
[package]
name = "service_app"
version = "0.2.0"
entry = "src/main.tr"

[dependencies]
json_helpers = { path = "../json_helpers" }
trout-json = "0.4.0"                       # from trout:public
http_client = { git = "https://example.com/petal-labs/http.git", rev = "0123456789abcdef0123456789abcdef01234567", allow_effects = ["Net", "Async", "Clock"] }

[verify]
rlimit = 200000
strict = true

[trust]
modules = []
packages = []
```

## Common Package Workflows

```bash
# Add a local path or commit-pinned git dependency
trout add helpers --path ../helpers
trout add netkit --git https://example.com/netkit.git --rev <40-char-sha> --allow-effect Net

# Add a registry dependency; a missing grant prints a review and an exact re-run line
trout add trout-http@1.3.0
trout add trout-http@1.3.0 --allow trout-http:Net --trust-ffi trout-tls
trout add trout-http@1.3.0 --json        # the same review for agents

# Lock, fetch, and vendor for 100% offline reproducible builds
trout fetch --locked
trout vendor -o vendor/
trout verify --offline --locked --manifest trout.toml
```
