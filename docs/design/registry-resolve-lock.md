# Consumer Resolution, Verification, Grants, and `trout.lock` v2

This document captures the architectural decisions for resolving, authenticating, verifying, locking, and vendoring packages from the `trout:public` registry, as well as publishing packages that depend on other registry packages. It builds on [registry-sparse-index.md](registry-sparse-index.md) and [registry-publishing.md](registry-publishing.md) (see [docs/registry-v0.3.md](../registry-v0.3.md) for protocol details).

## Intent

A consumer should be able to add a registry dependency (for example `trout add trout-http@1.3`), review the exact capabilities and trust surface required by the package and its transitive dependencies, explicitly grant them, and obtain a `trout.lock` that reproduces the identical accepted dependency graph on any machine—including completely offline machines working from vendored material.

The registry signature authenticates bytes and nothing else. Every security-relevant claim in the release record (source tree, dependency edges, ambient effects, FFI declarations, `@unverified` modules) is re-derived locally and checked against the record. Every proof obligation is verified locally, and only the root `trout.toml` can grant capabilities.

## Security Invariants

- A signature, release record field, or cached artifact never adds a capability grant or promotes `unknown`, `refuted`, FFI, or `@unverified` code to proven.
- Unauthenticated bytes never become visible to resolution, type/effect checking, builds, or the lockfile.
- Failed operations never mutate `trout.toml` or `trout.lock` and always clean up staging directories.
- A warm cache must never produce a different verification or policy verdict from a cold run.
- Registry packages pass through the exact same checker, policy, and verifier pipeline as `path` and `git` dependencies—never a weaker fast path.
- `fetch`, `update`, `build`, and `verify` never silently widen grants or interactively prompt for them.

## Architecture Decisions & Tradeoffs

### 1. Registry Packages as Verified Sources (Unified Pipeline)

Two integration architectures were evaluated:

1. **Registry as a verified source feeding the existing workspace pipeline (chosen):** A `RegistryBackend` resolves versions from signed metadata, authenticates and safely extracts selected archives into an integrity-verified source cache, and hands the extracted directories to the same workspace resolver, checker, policy engine, and verifier used by `path` and `git` dependencies. A dedicated record-comparison pass verifies that locally derived package facts match the signed release record.
   - Guarantees one enforcement path for all dependency sources.
   - Tradeoff: cold workspaces run full local checking and verification on registry packages.
2. **Separate cached-verdict acceptance pipeline (rejected):** Running admission-style checks once per package and caching a global "accepted" verdict creates a second enforcement path that can drift from `path`/`git` checks and risks stale or context-dependent verdicts.

To preserve acyclic crate dependencies (`trout-registry` depends on `trout-check`), `trout-check` defines a generic `RegistryBackend` seam, registry pin types, and `trout.lock` v2 serialization, while `trout-registry` implements the backend on top of `RegistryClient`.

### 2. Local Verification Is Authoritative

Every proof obligation of every resolved registry package is derived from the resolved source, transitive specs, and local verifier context, and verified locally:

- Release records with `proof_manifest: null` are verified directly by the local verifier.
- If a release record declares a `proof_manifest`, the client fetches and integrity-checks its digest (failing if missing or modified), but does not skip local obligations based on its contents.
- When a package's obligations require `cvc5` and `cvc5` is unavailable, acceptance fails hard (`E0178`) rather than downgrading to a warning.

### 3. Explicit Grant Review UX (Refuse-and-Re-run)

Three grant workflows were considered when a dependency requires effects, FFI, or `@unverified` trust not yet granted in the root manifest:

1. **Refuse with structured review and exact grant flags (chosen):** When required grants are missing, `trout add` / `trout update` changes nothing (`E0179`, also available as `--json`) and prints each package's effects, FFI/`@unverified` surface, publisher-claimed proof counts, dependency paths, missing grants, and an exact `re-run with:` command using repeatable flags:
   - `--allow <pkg>:<Effect>` (writes `allow_effects` on direct dependencies, or `[capabilities]` for transitive packages)
   - `--trust-ffi <pkg>` (writes `[trust].ffi`)
   - `--trust-unverified <pkg>` (writes `[trust].unverified`)
   Flags must cover the exact required set; partial grants refuse again with the remaining review. This works identically for humans, CI scripts, and coding agents.
2. **Refuse and ask the user to edit `trout.toml` manually (rejected):** Error-prone for transitive dependency graphs.
3. **Interactive confirmation prompts (rejected):** Breaks non-interactive CI and agent workflows and risks rubber-stamping.

`fetch`, `build`, `run`, `test`, and `verify` never accept grant flags.

## Design

### Manifest and Trust Anchor

- Version-only dependencies (`foo = "^1.2"`) and explicit `registry = "trout:public"` entries resolve against `trout:public`. Any other registry ID is rejected (`E0170`).
- **Trust anchor:** The CLI embeds `registry/trout-public/1.root.json` and its `.sig` directly in the binary and walks forward through the root chain as newer roots are published.
- **Origins:** Defaults to `https://petal-labs.github.io/trout-index/`. `TROUT_REGISTRY_ORIGIN` may override the transport origin with an `https://` URL or local directory path, but never replaces the compiled-in trust anchor.

### Cache Layout and Atomicity

Under `<global_cache_dir>/registry/`:

- `trout-public/state/` — verified client rollback/freshness state
- `blobs/sha256/<aa>/<digest>` — content-addressed archives and declared proof manifests (written only after size and SHA-256 checks pass)
- `staging/<unique>/` — temporary extraction directory; never read by resolution or checking, and always removed on exit
- `src/<name>-<version>-<archive8>/` — immutable, content-addressed, **integrity-verified** source cache moved atomically via rename from staging
- `.lock` — lock file coordinating concurrent CLI runs sharing the cache

An entry in `src/` certifies only consumer-independent integrity facts (authenticated archive, matching `source_tree_hash`, matching manifest name/version/dependency edges, no build scripts). Workspace-specific acceptance (capability grants, checker results, verification verdicts) is never cached globally and lives only in the workspace's `trout.lock`.

### Minimal Version Selection (MVS)

- Available versions come from `VerifiedVersionList::selectable()`, plus any currently locked version even if yanked (so locked builds keep working).
- Dependency edges are read lazily from signed release records only for versions MVS considers.
- Revoked versions are never selectable, including when pinned in an existing lock.
- One package name must resolve to a single source kind across a workspace graph; reaching the same package name via both a registry dependency and a `path`/`git` dependency is an error reporting both dependency paths.

### Materialization and Record Comparison

For each selected registry package:

1. Authenticate via `verify_locked` (when locked: ignores yanks, enforces revocations) or `release()` (when resolving fresh).
2. Fetch the archive (checking size and SHA-256), extract into staging under `<name>-<version>` with safe-extraction limits, and reject build scripts.
3. Recompute `source_tree_hash` and verify the extracted manifest's name, version, and dependency edges match the signed record; rename into `src/` on match, or delete staging and fail on mismatch.
4. If `proof_manifest` is non-null, fetch and verify its digest.
5. Run the standard workspace pipeline: capability policy, type/effect checker, spec closure, and verifier.
6. Compare locally derived package-owned facts against the signed record (`E0176`):
   - **Compared strictly:** archive digest/size, `source_tree_hash`, manifest name/version/dependency edges, non-`@test` ambient `effects`, `ffi`, and `unverified`.
   - **Displayed as publisher claims (not compared):** `spec_closure_hash`, `proof_counts`, `toolchain`, and `verifier_profile`, because these depend on the publisher's verifier policy, solver version, and resolved dependency versions, whereas local verification decides acceptance under the consumer's own policy.

To prevent drift between publishing and consumption, both `trout publish` and consumer record comparison share the same summary-derivation logic.

### Early Pre-Download Policy Check

Before downloading archives, the client compares each resolved release record's declared `effects`, `ffi`, and `unverified` fields against the root manifest's grants. Missing grants fail immediately with the grant review without downloading archives. The post-extraction checker and record comparison remain authoritative so a dishonest record that under-declares capabilities still fails.

### `trout.lock` v2

- `LOCKFILE_VERSION` is `2`. The parser reads v1 and v2 seamlessly (rejecting higher versions with `E0172`) and always writes v2; existing `path` and `git` entries remain unchanged when upgraded from v1.
- Registry entries record `source = "registry+<id>"`, `version`, `record_sha256`, and `archive_sha256` alongside `source_hash`, `spec_closure_hash`, `allow_effects`, trust flags, and `dependencies`.
- `lock_hash` covers `record_sha256` and `archive_sha256`.
- `trout.lock.spec` remains an independent spec-drift baseline.

### Command Acceptance Matrix

| Command | Network | Writes Lock | Registry Handling |
| --- | --- | --- | --- |
| `trout add` | Yes (unless `--offline`) | On full success | Resolve → grant review → materialize → check → compare record → local verify → atomic write of `trout.toml` + `trout.lock` |
| `trout update [pkg]` | Yes (unless `--offline`) | On full success | Same as `add` for newly selected packages; re-authenticates and re-checks unchanged pins |
| `trout fetch` | Yes (unless `--offline`) | Without `--locked`, on full success | `--locked` authenticates and materializes exact lock without resolving |
| `trout verify [--locked]` | Only for missing blobs (unless `--offline`) | Never | Authenticate against lock → materialize → check → compare record → verify every obligation locally |
| `trout build \| run \| test [--locked]` | Only for missing blobs (unless `--offline`) | Never | Authenticate against lock → materialize → check → compare record; verification follows standard command behavior |

### Vendoring and Offline Builds

- `trout vendor` writes signed registry metadata and blobs into `vendor/registry/trout-public/` in standard feed layout (root chain, `registry.json` + `.sig`, used version lists + `.sig`, release records + Sigstore bundles, and relative-path blobs) and records registry pins (`registry_id`, `record_sha256`, `archive_sha256`) in `vendor/vendor.toml`.
- Under `--offline`, the client imports the vendored feed into local verified state using full cryptographic verification (root chain and signatures) while skipping expiry checks.
- Rollback rules still hold during import: if the local cache already holds a newer root or generation than the vendor snapshot, the newer local copy is kept so newer revocations remain active.
- Offline builds never touch the network and report revocation freshness (`revocations as of root <n> (expires <date>)`). Revocations published after the latest local or vendored root are not visible until the next online run.

### Publishing Packages with Registry Dependencies

- `trout publish` gates resolve registry dependencies (including dev-dependencies for the test gate) through the exact same resolver, capability policy, record comparison, and local verification pipeline as consumers.
- Release records list the package's own `effects`, `ffi`, and `unverified` surface (independent of resolved dependency versions) along with same-registry dependency requirements.
- At admission (`trout registry admit`), registry dependencies are resolved strictly offline from the index's own local `--feed` directory with a fresh cache. Unlisted, yanked, or revoked dependencies reject admission.
