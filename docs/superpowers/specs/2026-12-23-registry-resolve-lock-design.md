# Resolve, verify and lock public registry packages (#33): design

Part of #18 (v0.3.0). Builds on #15 (package manager), #31 (registry protocol and client)
and #32 (publishing and the live `trout:public` feed). Issue #30 (exact proof matching) is
open, and this design deliberately does not depend on it.

## Intent

A consumer should be able to write `trout add trout-http@1.3`, review exactly what the
package and its transitive dependencies need, grant that explicitly, and get a
`trout.lock` that reproduces the same accepted graph on any machine. That includes a clean
machine with no network, working from vendored material.

The registry signature is never the reason a package is trusted. It authenticates the
bytes, and nothing more. Everything the record claims (tree, specs, effects, FFI,
`@unverified`, dependency edges) is re-derived locally and compared. Every proof
obligation is verified locally, and only the root manifest can grant capabilities.

## Goals

- Registry dependencies (`name = "1.2"` or `{ version = "1.2" }`) resolve from the signed
  `trout:public` feed with the existing Minimal Version Selection (MVS) solver. The solver
  keeps compatible lock pins and supports explicit `trout update`.
- Only the selected versions' archives are downloaded. Each is authenticated (publisher
  authorization, signature, Sigstore evidence, size, SHA-256) before it is unpacked, and
  unpacked into staging with the existing safe-extraction limits.
- Registry packages then go through the **same** pipeline as path and git dependencies:
  root-only grants, the checker, and the local verifier. On top of that, the signed record
  is compared against what was computed locally.
- When a package needs a capability or trust the root has not granted, the command refuses
  with a review and the exact flag that grants it (Option B, below).
- `trout.lock` v2 pins the registry id, version, release record digest and archive digest
  for each registry package, alongside the existing hashes.
- `trout vendor` carries enough signed metadata to verify, fetch and build offline against
  the compiled-in trust root.
- Packages **with** registry dependencies can be published. `trout publish` gates and
  trout-index admission resolve registry dependencies with the new resolver, instead of
  refusing with "requires registry resolution (#33)". See "Publishing non-leaf packages".

## Non-goals

- **Using supplied proofs (#30).** Local verification is authoritative. A release that
  declares a proof bundle has it integrity-checked, but its proofs are never used to skip
  an obligation. #30 adds that later behind the same seam.
- **Registries other than `trout:public`.** The manifest and lock carry a registry id so
  more can be added later. In v0.3, any other id is refused.
- **`trout info` (#34) and `trout search` (#35).** The review that Option B prints is a
  first version of #34's output, and #34 extends it.
- **Rekor v2, OCI (#37) and S3 migration (#36).**
- **General semver range syntax.** Requirements stay at the existing `^x.y.z`, `x.y.z`,
  `>=x.y.z` (all meaning compatible minimum) and `=x.y.z` (exact).

## Anti-goals (failure even if it "works")

- A signature, a record field or a cached verdict ever adds a grant, or promotes
  `unknown`, `refuted`, FFI or `@unverified` code to proven.
- Bytes that have not passed the integrity checks become visible to resolution, checking,
  building or the lock. A failed operation changes `trout.lock` or `trout.toml`. The
  integrity-verified source cache may keep a download whose later checks failed (see
  "Trust anchor, origins, state and cache").
- A warm cache gives a different verdict from a clean run.
- Registry packages get a second, weaker enforcement path that drifts from path and git.
- `fetch`, `update`, `build` or `verify` silently widen grants, or prompt for them.

## Constraints

- No new crate dependencies. `trout-kernel` stays untouched, dependency-free and
  `unsafe`-free. Every crate keeps `#![forbid(unsafe_code)]`.
- Crate direction: `trout-registry` depends on `trout-check`, so the registry provider
  lives in `trout-registry` (or `trout-cli`), never in `trout-check`. `trout-check` only
  gains the generic hooks it needs, such as a registry pin kind and lock fields.
- New diagnostics get stable codes in an unused block. The builder picks it next to the
  existing package-manager codes (E016x) or registry codes (E05xx), checks that it is
  free, and documents it.
- The existing path, git and workspace behavior and lock compatibility are preserved.

## Decisions made with the maintainer

1. **Proofs (#30): local verification is authoritative.** Every obligation of every
   registry package is re-derived from the resolved source, transitive specs and the
   local verifier context, and verified locally.
   - A record with `proof_manifest: null` is the normal case today.
   - A record that declares a bundle must have it present and matching its digest, or
     acceptance fails. That is the issue's "stripped or modified declared bundle" case.
   - The bundle's contents are not used.
   - Consequence: when a package's obligations need cvc5, the consumer needs cvc5 too.
     Acceptance without it fails with E-code "install cvc5" guidance. It is never
     downgraded to a warning.
2. **Grant UX: refuse with a review and an explicit flag (Option B).** When resolution
   needs a grant the root does not hold, the command changes nothing and prints a review:
   - each registry package with its effects, FFI and `@unverified` surface, and its proof
     counts;
   - the dependency path that requires each item;
   - which grants are missing;
   - an exact `re-run with: trout add trout-http --allow Net --trust-ffi trout-http`
     line.

   **Flag syntax (my call, after the builder check).**
   - `--allow <pkg>:<Effect>` (for example `--allow trout-http:Net`),
     `--trust-ffi <pkg>` and `--trust-unverified <pkg>`. Each can be repeated.
   - Each flag names the package it grants to.
   - For a direct dependency, `--allow` writes that dependency's `allow_effects`. For a
     transitive package, it writes `[capabilities] <pkg> = [...]`.
   - The trust flags write `[trust].ffi` and `[trust].unverified`.
   - The flags write exactly the stated grants. The flag set must cover everything the
     review lists; a partial grant is refused with the review again.

   `trout add` and `trout update` take these flags. When an update needs a new grant, it
   is refused with the review and a `re-run with: trout update <pkg> --allow …` line, and
   the lock is left alone. `fetch`, `build` and `verify` never take grant flags, never
   prompt and never widen. The review also has a `--json` form for agents.
3. **Architecture: a registry package is a verified source, like a git dependency
   (Option A).** Details below.
4. **Publishing packages with registry dependencies is in scope.** See "Publishing
   non-leaf packages".

## Approaches considered

- **A. Registry as a verified source (chosen).** A registry provider resolves versions
  from signed version lists, authenticates and safely extracts the selected archives, and
  hands the extracted directory to the existing workspace pipeline. A new check compares
  the signed record to the locally derived values.
  - Least new code.
  - One enforcement path for every source kind.
  - Cost: registry packages always get full local checking and verification on a cold
    cache.
- **B. A separate acceptance pipeline.** Reuse the #32 admission machinery (`run_gates`,
  `derive_summary`) to accept each package once and cache a verdict, then treat accepted
  packages as already checked.
  - Faster afterwards.
  - Rejected: a second enforcement path that can drift, and a verdict cache that must be
    proven equal to a clean run, which is exactly the trap #30 describes.
- **Grant UX alternatives:**
  - (A) refuse and explain, with the user editing `trout.toml` by hand;
  - (C) an interactive prompt.

  Option B was chosen over both. It keeps granting explicit and reviewable, and it works
  for agents and CI.

## Design

### Manifest

- `DependencySource::Registry` gains `registry_id: String`. A version-only dependency
  means `trout:public`.
- An optional `registry = "trout:public"` key is accepted. Any other value fails with a
  diagnostic: only `trout:public` is supported in v0.3.
- `trout add name@ver` with no `--path` or `--git` adds a registry dependency (already
  true today). The manifest editor writes the version requirement and, only with Option B
  flags, the grants.

### Trust anchor, origins, state and cache

- **Anchor.** The CLI embeds `registry/trout-public/1.root.json` and its `.sig` with
  `include_bytes!`. Newer roots are walked and cached by the client as #31 specifies.
- **Origins.** The default origin is `https://petal-labs.github.io/trout-index/`. An
  override (env var or config; builder picks the name, for example
  `TROUT_REGISTRY_ORIGIN`) accepts an `https://` URL or a local directory, which tests and
  mirrors use through `DirTransport`. The override replaces the default origin. It never
  replaces the anchor.
- **State.** The client state lives under `<cache>/registry/trout-public/state/`, with
  `<cache>` from `global_cache_dir`.
- **Blob store.** `<cache>/registry/blobs/sha256/<aa>/<digest>` holds archives and declared
  bundles, written only after the size and digest checks pass.
- **Staging.** `<cache>/registry/staging/<unique>/`. Extraction always happens here.
  Nothing in staging is ever read by resolution or the checker.
- **Accepted source cache.** `<cache>/registry/src/<name>-<version>-<archive8>/` is
  immutable, and content moves in by rename from staging. It means **integrity-verified**:
  - the archive is authenticated;
  - the tree hash equals `record.source_tree_hash`;
  - the manifest name, version and dependency edges equal the record;
  - there are no build scripts.

  These facts don't depend on the consumer. Workspace-specific acceptance (grants, checker
  verdicts, proof results) is recorded only in the workspace's `trout.lock`. It is never
  cached globally as a verdict.

  **(My call, after the builder check.)** The checker and verifier read registry sources
  from this cache. When a later, workspace-specific check fails (grants, record
  comparison, checker, verifier), the integrity-verified directory stays. It is
  content-addressed and verdict-free, so keeping it cannot change any outcome.
  "No failed operation changes accepted state" means `trout.lock` and `trout.toml`.
  Staging directories are always removed.

### Resolution (MVS)

- A `RegistryProvider` implements `PackageProvider` for registry dependencies:
  - `available_releases(name)` returns `VerifiedVersionList::selectable()`, plus the
    locked version even when it is yanked, so existing locks keep working.
  - Edges come from the signed record's `dependencies`.
  - Records are fetched lazily, only for versions MVS actually considers.
  - Revoked versions are never available, including locked ones; the result is a hard
    error.
- `PinKind` gains `Registry` (or `MinVersion` with registry metadata; builder call).
  `CandidateRelease` gains the registry id, `record_sha256` and `archive_sha256`, so the
  digests flow into the lock.
- **Mixed graphs.** A registry package's dependencies are always registry dependencies:
  records only allow same-registry edges. A path or git dependency may depend on registry
  packages. One name resolves to one package across sources. A name that is both a
  registry and a non-registry dependency in the same graph is an error, with both paths
  shown.
- Acceptance example from the issue: minimums `1.1.0` and `1.3.0`, with `1.4.0` also
  published. A fresh resolve selects `1.3.0`, `trout update` can move it to `1.4.0`, and a
  yank of `1.3.0` stops new selection but keeps an existing lock on those exact bytes.

### Materialization and record comparison

For each selected registry package, in order:

1. Authenticate:
   - with a lock: `verify_locked` against the lock digests (yanks are ignored, revocation
     is enforced);
   - without one: `release()`.
2. Fetch the archive with `fetch_blob` (size and digest checked), using the blob store as a
   cache.
3. Extract into staging with `extract_tar` and `ArchiveLimits::DEFAULT`, under the expected
   root `<name>-<version>`. Reject build scripts.
4. Recompute the tree hash. Parse the manifest and compare its name, version and
   dependency edges with the record. On a match, rename into the accepted source cache.
   On any mismatch, delete the staging directory and fail, naming the field.
5. If the record declares a `proof_manifest`, fetch it and check its digest. Fail if it
   is missing or differs. Store the bundle in the blob store and do nothing else with it.
6. The workspace pipeline then treats the accepted directory like a git checkout:
   policy, checker, spec closure and verifier.
7. After checking, compare these locally derived values with the record, exactly:
   - published effects: the ambient effects of the package's own non-`@test` code, as #32
     defines them;
   - `ffi`;
   - `unverified`.

   These describe only the package's own code, so they don't depend on the consumer's
   verifier policy, kernel version or selected dependency versions. Any difference fails
   ("inconsistent effect summary"), naming the package and field. Together with steps 1–4
   (archive, tree hash, manifest edges), that is the full set of compared fields.

   **(My call, after the builder check.)** These record fields are **not** compared:
   - `spec_closure_hash`, `proof_counts`, `toolchain` and `verifier_profile` depend on the
     publisher's verifier policy, kernel and cvc5 version, and, for packages with
     dependencies, on the dependency versions the publisher resolved;
   - the source they derive from is already pinned by the tree hash;
   - local verification under the consumer's own policy decides proofs.

   The review shows these fields as publisher claims, labelled as such. The lock records
   the consumer's own `spec_closure_hash`, as today.

   Reuse #32's derivation (`derive_summary` and helpers, now private in
   `trout-cli/src/publish_cmd.rs`) by moving it to a shared crate, so the publisher and
   the consumer compute these values with one implementation.

### Policy

- These stay exactly as they are for path and git dependencies:
  - grants (`allow_effects`, `[capabilities]`, `[trust].ffi`, `[trust].unverified`) come
    only from the root manifest;
  - widening is a violation (`Alloc` is exempt as today);
  - FFI and `@unverified` need explicit trust.
- **Early review.** Before downloading anything, the record's declared `effects`, `ffi` and
  `unverified` across the resolved graph are compared with the root's grants. Missing
  grants trigger the Option B refusal without fetching archives. The authoritative check
  is still the checker run on the extracted source, and step 7 makes a record that
  under-declares fail anyway.
- Diagnostics name the package, the full dependency path from the root, and the missing
  grant. Example: a transitive `Net` escalation through `a → b → c`.

### Commands: when a registry package is accepted

| Command | Network | Writes lock | What runs for registry packages |
|---|---|---|---|
| `trout add` | yes, unless `--offline` | yes, on full success | resolve; Option B review; materialize; checker; record comparison; **local verification of every registry package**; then write `trout.toml` and `trout.lock` together |
| `trout update [name]` | yes, unless `--offline` | yes, on full success | same as add for anything newly selected; unchanged pins are re-authenticated (`verify_locked`) and re-checked |
| `trout fetch` | yes, unless `--offline` | only without `--locked`, on full success | same as update for the current requirements; `--locked` authenticates and materializes exactly the lock and never resolves |
| `trout verify [--locked]` | only if needed for missing blobs, unless `--offline` | never | authenticate against the lock, materialize, check, compare the record, run the local verifier on every obligation |
| `trout build`, `run`, `test` `[--locked]` | as verify | never | authenticate against the lock, materialize, check, compare the record; verification follows the command's existing behavior for path and git dependencies |

- Every command writes `trout.lock` (and `trout.toml` for `add`) only at the end of a fully
  successful run, by atomic replace. On failure nothing is written, and nothing from
  staging is promoted.
- `--locked` with no lock, or with a lock that doesn't satisfy the manifest, fails as it
  does today.

### `trout.lock` v2

- `LOCKFILE_VERSION` becomes 2. The parser accepts 1 and 2 and refuses anything higher
  with an upgrade message. Writing always produces 2. A v1 lock with only path and git
  entries converts without changing those entries.
- A registry package entry has:
  - `source = "registry+trout:public"`;
  - `version`;
  - `record_sha256` and `archive_sha256`;
  - the existing `source_hash`, `spec_closure_hash`, `allow_effects`, trust and
    `dependencies` fields.

  `lock_hash` covers the new fields.
- `verify_resolved_against_lock` gains a registry branch. It compares the registry id,
  version and both digests (through `verify_locked`) in addition to the existing hash and
  capability checks.
- `trout.lock.spec` stays an independent baseline and is unchanged.

### `trout vendor` and offline

- `trout vendor` writes `vendor/registry/trout-public/` in feed layout:
  - the root chain up to the client's current root;
  - `registry.json` and its `.sig`;
  - every used version list with its `.sig`;
  - every used record and Sigstore bundle;
  - every used blob (archives and declared bundles).
- `vendor/vendor.toml` entries for registry packages gain `registry_id`, `record_sha256`
  and `archive_sha256`. Path and git vendoring are unchanged.
- **Offline (`--offline`). My call, after the builder check.**
  - The vendored feed is **imported** into the client state before the offline client
    runs. Each vendored document is verified exactly as an online fetch would be (root
    chain from the anchor, signatures), except that expiry is not checked, and then stored
    as a verified copy.
  - Rollback rules apply as usual, and the newer copy wins.
    - If the cache already holds a newer root, `registry.json` or version list than the
      vendor snapshot, the cached one stays and the older vendored copy is skipped. This
      is not an error.
    - So a newer cached root's revocations still apply.
  - Records, bundles and blobs are immutable and are imported by digest.
  - The offline client then reads only verified state and the blob store. It never
    touches the network.
  - The vendored feed uses relative blob paths only, with no absolute `blob_routes`.
  - This needs a small `trout-registry` client change: an `import_from_dir` (or similar)
    that verifies and stores without the expiry check. Today's offline mode reads only
    existing state.
  - Revocation is checked against the newest root available locally, which is the
    vendored chain or the cached root, whichever is newer.
- **Acceptance test from the issue.** On a clean machine with networking disabled and an
  empty cache, these succeed from vendored material:
  - `trout fetch --locked --offline`;
  - `trout verify --locked --offline`, which needs cvc5 if the obligations need it;
  - a locked offline build.
- **Revocation offline (to document).** An offline build knows only the revocations in the
  newest root it has: the vendored chain or the cached root. A revocation published after
  the vendor snapshot is invisible until the next online run, and the output says how old
  the newest root is. Yanks don't affect locked builds, online or offline.

### Publishing non-leaf packages (decided with the maintainer: in scope)

- **The publish gates.** `trout publish` (`--dry-run`, `--stage-only`, the gate job) no
  longer refuses registry dependencies.
  - The gates resolve them with the same resolver and acceptance as `trout fetch`:
    signed metadata, MVS, integrity, grants, checker, record comparison and local
    verification.
  - The publisher's own `trout.toml` grants apply, exactly as for any consumer.
- **The record.** `dependencies` lists the same-registry requirements as written. The
  record's `effects`, `ffi` and `unverified` describe the package's own code only (as
  #32), so they don't depend on the resolved dependency versions. `proof_counts` and
  `spec_closure_hash` are the publisher's own values under its resolution. Consumers don't
  compare them (step 7).
- **Admission (trout-index).** `trout registry admit --gates static` resolves registry
  dependencies from the index's own checked-out feed (origin = the local `feed/`
  directory, so no network) and runs the same checks.
  - A dependency that is not yet admitted, or is yanked, rejects the release. Revoked
    always rejects. Yanked means "not selectable for new resolution", and a publish is a
    new resolution.
  - Admission's dependency edges come from the signed records in the feed.
  - The trout-index workflows need only the toolchain pin bump and any new flag for the
    feed origin. Nothing else changes there.
- **Tests.** A two-level fixture: `b` depends on `c`. It covers publishing `b` after `c`
  is admitted, refusal while `c` is missing or yanked, and admission of `b` against the
  feed.

### Failure cases the tests must cover (cold, cached and vendored)

Each case fails. None changes `trout.lock` or `trout.toml`, none leaves a staging
directory behind, and none puts content that failed an integrity check into the source cache. Cases:

- a changed archive byte;
- a stripped declared bundle and a modified declared bundle;
- a record signed by the wrong identity;
- a modified dependency edge (record vs manifest);
- an inconsistent effect summary (record says no `Net`, code uses `Net`);
- a refuted or unknown obligation (the "invalid proof" case, since local verification is
  authoritative);
- a transitive `Net` escalation, unapproved FFI, and unapproved `@unverified`;
- a revoked locked version;
- a yanked locked version, which **succeeds**.

The MVS example above is also a test. Tests use the `trout-registry` testkit fixture feeds
served through the origin override as a local directory. No test needs the network. The
existing `#[ignore]` live tests keep covering `trout:public`.

## What is left to the builder

- **Crate layout:**
  - where the moved `derive_summary` code lives (`trout-registry` or a new module in
    `trout-check`, whichever the dependency direction allows);
  - whether `RegistryProvider` lives in `trout-registry` or `trout-cli`.
- **Names:** the origin override variable, the diagnostic code block, the exact `PinKind`
  shape, and the review's text and JSON layout (consistent with existing `--json` output).
- Whether `trout add` fetches all records up front for the review, or only for selected
  versions. Either way, the review must list the whole selected graph.
- **Cache housekeeping:** staging cleanup after crashes, and concurrent runs sharing the
  cache, for which a lock beside the cache like #32's feed lock is acceptable.
- **Docs to add or update:** a #33 section in `docs/registry-v0.3.md` (consumer
  behavior, offline revocation), `docs/book/src/packages-and-workspaces.md` (registry
  dependencies, grants, vendor), the lock format in `docs/spec-v0.2.md` or its successor,
  and the CHANGELOG.
