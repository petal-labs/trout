# Registry resolve, verify and lock (#33) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Let consumers add, resolve, verify, lock, vendor and build `trout:public` registry packages. The signature authenticates the bytes, but every claim the package makes is re-derived locally, and only the root manifest can grant capabilities. Packages that themselves have registry dependencies can be published.

**Architecture:** `trout-check` gains a registry-agnostic `RegistryBackend` trait, a registry pin kind, and lock v2. Its resolver calls the backend for `DependencySource::Registry`. `trout-registry` implements the backend on top of `RegistryClient`. The backend handles the content-addressed blob store, staging, safe extraction and an integrity-verified source cache. The materialized directory then goes through the existing checker and verifier as a git checkout would. `trout-cli` wires the backend, using the embedded root and an origin override, into `add`, `update`, `fetch`, `verify`, `build`, `run`, `test`, `vendor` and `publish`. It also adds the Option B grant review and the record comparison.

**Tech Stack:** Rust workspace. Hand-rolled TOML and JSON parsers. `trout-registry` holds the client, testkit fixture feeds, `DirTransport` and `CurlTransport`.

**Spec:** `docs/superpowers/specs/2026-12-23-registry-resolve-lock-design.md`. The protocol is in `docs/registry-v0.3.md`, and the #31 design is `docs/superpowers/specs/2026-12-22-registry-sparse-index-design.md`.

## Global Constraints

- No new crate dependencies. Every crate keeps `#![forbid(unsafe_code)]`. `crates/trout-kernel` stays untouched, dependency-free and `unsafe`-free.
- `trout-check` must not depend on `trout-registry`, because `trout-registry` already depends on `trout-check`. Registry code lives in `trout-registry` or `trout-cli`.
- Registry id `trout:public` is the only id supported in v0.3. Any other `registry = "…"` is refused.
- Default origin: `https://petal-labs.github.io/trout-index/`. The override is the env var `TROUT_REGISTRY_ORIGIN` (an `https://` URL or a local directory path). The anchor is always the embedded `registry/trout-public/1.root.json` and `.sig`.
- Cache layout under `global_cache_dir()` (`<cache>`):
  - `registry/trout-public/state/`
  - `registry/blobs/sha256/<aa>/<hex>`
  - `registry/staging/<unique>/`
  - `registry/src/<name>-<version>-<first 8 hex of archive sha256>/`
  - lock file `registry/.lock`
- `trout.lock` `version = 2`. Read 1 and 2, refuse anything above 2, always write 2. A registry entry has `source = "registry+trout:public"`, `record_sha256` and `archive_sha256`. `lock_hash` covers both digests.
- Record fields compared exactly with local values: archive digest and size, `source_tree_hash`, manifest name, version and dependency edges, `effects`, `ffi` and `unverified`. These are never compared: `spec_closure_hash`, `proof_counts`, `toolchain` and `verifier_profile`. The review shows them, labelled as publisher claims.
- Local verification is authoritative. A declared `proof_manifest` must be present and match its digest; its contents are never used. If verification needs cvc5 and cvc5 is absent, acceptance fails and is never turned into a warning. Nothing is ever promoted from `unknown`, `refuted`, FFI or `@unverified` to proven.
- Grant flags, on `trout add` and `trout update` only:
  - `--allow <pkg>:<Effect>` writes `allow_effects` on a direct dependency, or `[capabilities] <pkg>` for a transitive one;
  - `--trust-ffi <pkg>` and `--trust-unverified <pkg>` write `[trust].ffi` and `[trust].unverified`;
  - a partial grant is refused with the review.
- Failure atomicity: `trout.lock` and `trout.toml` are written only at the end of a fully successful run, by atomic replace. Staging is always removed. The source cache contains only integrity-verified content.
- New diagnostics use one free code block, picked in Task 1. The block is documented in the error tables, and each code is stable.

## Review Focus

1. **Two `trout fetch` runs sharing one cache at the same time.** Both should succeed with one copy of each blob and source dir, with no half-written dirs. The test is in Task 5 (`concurrent_materialize_shares_cache`).
2. **A v0.2 project with a v1 lock and only path or git dependencies, upgraded to this trout.** Build and verify should work unchanged, and the next lock write should produce v2 with byte-identical path and git entries. The test is in Task 2 (`v1_lock_reads_and_rewrites_as_v2_unchanged`).
3. **The origin is unreachable, but the lock and all blobs are cached.** `trout build --locked` should succeed without the network. Online mode must not need fresh mutable metadata to build from a lock. The test is in Task 6 (`locked_build_with_dead_origin_and_warm_cache`).
4. **A requirement that only yanked versions satisfy, with no lock.** It should be a clear error, "only yanked versions of X match ^1.2", rather than a generic "no version found". The test is in Task 3 (`only_yanked_versions_match_is_explained`).
5. **The same package name reached both as a registry dependency and as a path or git dependency.** This should be an error that shows both dependency paths. The test is in Task 3 (`registry_and_path_same_name_conflict`).

---

### Task 1: Registry dependency source in the manifest

**Files:**
- Modify: `crates/trout-check/src/manifest.rs` (the `DependencySource` enum near `:21`, the version-only dependency case near `:176` and the accepted-keys list near `:664-690`)
- Modify: `crates/trout-check/src/pkg/edit.rs` (the `Registry` arm near `:28`)
- Modify: the diagnostics table where E016x codes are documented (find it with `grep -rn E0161 crates docs`)
- Test: `crates/trout-check/tests/package_manager.rs`

**Interfaces:**
- Produces: `DependencySource::Registry { registry_id: String }`, with `pub const PUBLIC_REGISTRY_ID: &str = "trout:public"` in `trout-check/src/manifest.rs`. `trout-registry`'s `publish::PUBLIC_REGISTRY_ID` re-exports this constant instead of defining its own.
- Produces: the diagnostic code block for #33, chosen here.

- [ ] **Step 1: Write the failing tests:**
  - `version_only_dep_is_public_registry`: `foo = "^1.2.0"` and `foo = { version = "1.2.0" }` both parse to `Registry { registry_id: "trout:public" }`.
  - `registry_key_public_accepted`: `foo = { version = "1.2.0", registry = "trout:public" }` parses.
  - `other_registry_refused`: `registry = "acme:private"` fails with the new code, and the message contains `only trout:public is supported`.
  - `registry_key_with_path_refused`: `registry` together with `path` or `git` is refused.
  - `edit_writes_registry_dep_without_registry_key`: `trout add foo@1.2.0` writes `foo = "1.2.0"`.
- [ ] **Step 2: Run** `cargo test -p trout-check --test package_manager registry` and expect the tests to fail to compile.
- [ ] **Step 3: Implement the variant, the `registry` key and the edit-writer change.** Every `match` on `DependencySource` gets updated, and existing registry behavior (E0161 unless vendored) is unchanged for now. Pick the free code block, record it in the table, and use its first code here.
- [ ] **Step 4: Run** `cargo test -p trout-check` and expect PASS.
- [ ] **Step 5: Commit:** `feat(check): carry the registry id on registry dependencies`.

### Task 2: Lock v2 and registry pins

**Files:**
- Modify: `crates/trout-check/src/pkg/lockfile.rs` (constants at `:10-11`, entry struct, `lock_hash` at `:67`, the parser around `:203`/`:298`)
- Modify: `crates/trout-check/src/pkg/mvs.rs` (`PinKind`, `CandidateRelease`)
- Test: `crates/trout-check/tests/package_manager.rs`

**Interfaces:**
- Produces: `LOCKFILE_VERSION = 2`.
- Produces: `pub struct RegistryPin { pub registry_id: String, pub record_sha256: String, pub archive_sha256: String }`, in `mvs.rs`.
- Produces: `CandidateRelease.registry: Option<RegistryPin>`.
- Produces: `PinKind::Registry { registry_id: String, version_req: VersionReq }`.
- Produces: `LockedPackage.registry: Option<RegistryPin>`, serialized as `source = "registry+<id>"`, `record_sha256` and `archive_sha256`.

- [ ] **Step 1: Write the failing tests:**
  - `lock_v2_registry_entry_roundtrips`: write, then parse, then compare equal. Both digests appear in the text, and changing either digest in the text breaks the `lock_hash` check.
  - `v1_lock_reads_and_rewrites_as_v2_unchanged`: a checked-in v1 lock with one path and one git package parses. Re-serializing gives `version = 2`, and every path and git line is byte-identical to the original.
  - `lock_version_3_refused`: the message contains `newer trout`.
  - `registry_entry_requires_both_digests`: a registry entry with a missing or malformed (non-64-hex) digest is refused.
- [ ] **Step 2: Run** `cargo test -p trout-check --test package_manager lock` and expect FAIL.
- [ ] **Step 3: Implement the lock v2 fields, the version gate, the hash coverage and the pin types.** Existing callers construct `registry: None`.
- [ ] **Step 4: Run** `cargo test -p trout-check` and expect PASS.
- [ ] **Step 5: Commit:** `feat(check): lock v2 with registry pins`.

### Task 3: `RegistryBackend` seam in the resolver

**Files:**
- Create: `crates/trout-check/src/pkg/registry.rs`
- Modify: `crates/trout-check/src/pkg/workspace.rs`:
  - `ResolveOptions` at `:25`;
  - `collect_dep_edges` around `:1387` and its `Registry` arm at `:1565-1585`;
  - `verify_resolved_against_lock` at `:816`;
  - where resolved packages get their directory, by analogy with git checkouts.
- Modify: `crates/trout-check/src/pkg/mvs.rs`, so `pick_release` and the available-release filtering understand registry candidates.
- Test: `crates/trout-check/tests/registry_resolve.rs`, using an in-memory fake backend defined in the test.

**Interfaces:**
- Produces, in `trout-check/src/pkg/registry.rs`:
  ```rust
  pub struct RegistryVersion { pub version: SemVer, pub yanked: bool }
  pub struct RegistryRelease {
      pub pin: RegistryPin,
      pub deps: Vec<(String, VersionReq)>,        // same-registry edges from the signed record
      pub declared: DeclaredSurface,               // record claims, for review and early policy check
  }
  pub struct DeclaredSurface {
      pub effects: Vec<String>, pub ffi: Vec<String>, pub unverified: Vec<String>,
      pub proof_obligations: u64, pub proof_proved: u64,   // publisher claims, display only
  }
  pub trait RegistryBackend: Send + Sync {
      fn versions(&self, registry_id: &str, name: &str) -> Result<Vec<RegistryVersion>, ManifestError>;
      fn release(&self, registry_id: &str, name: &str, version: &SemVer,
                 locked: Option<&RegistryPin>) -> Result<RegistryRelease, ManifestError>;
      fn materialize(&self, name: &str, version: &SemVer, pin: &RegistryPin)
                 -> Result<PathBuf, ManifestError>;     // integrity-verified source dir
  }
  ```
- Produces: `ResolveOptions.registry: Option<Arc<dyn RegistryBackend>>`. The default is `None`, and the old E0161 message is kept when it is `None` and nothing is vendored.
- Produces: `ResolvedWorkspace`'s per-package record carries `registry: Option<RegistryPin>` and `declared: Option<DeclaredSurface>`.
- Rules:
  - Available releases are the non-yanked versions plus the locked version (even if it is yanked).
  - A revoked version is an error from the backend and is never filtered silently.
  - Edges come from `release().deps`.
  - `materialize` is called only for selected versions, after MVS converges.
  - When a lock exists, `release` is called with `Some(locked_pin)`, and the backend must authenticate against it.

- [ ] **Step 1: Write the failing tests (fake backend):**
  - `mvs_selects_highest_minimum_not_newest`: the root needs `a ^1.1.0`, `b` needs `a ^1.3.0`, and `1.1.0`, `1.3.0` and `1.4.0` exist. `a` resolves to `1.3.0`.
  - `update_advances_registry_pin`: `MvsMode::UpgradeAll`, or a target `a`, selects `1.4.0`.
  - `yank_excludes_new_selection_but_keeps_lock`: with `1.3.0` yanked and no lock, `1.4.0` is selected. With a lock on `1.3.0`, `1.3.0` is kept and the locked pin is passed to `release`.
  - `only_yanked_versions_match_is_explained`: the message contains `only yanked versions of a match ^1.3.0`.
  - `registry_and_path_same_name_conflict`: the error shows both dependency paths.
  - `lock_mismatch_on_registry_digest_fails`: the backend returns a different `archive_sha256` than the lock, and `verify_resolved_against_lock` fails with a new code naming the package and the field.
  - `materialize_called_only_for_selected`: the fake records its calls, and they are exactly the selected set.
  - `no_backend_keeps_e0161`: when `registry` is `None`, the existing error is unchanged.
- [ ] **Step 2: Run** `cargo test -p trout-check --test registry_resolve` and expect FAIL.
- [ ] **Step 3: Implement the module, the option and the resolver branch.** Directory handling for a materialized registry package mirrors git checkouts. Policy computation is unchanged, so registry packages get root-only grants automatically.
- [ ] **Step 4: Run** `cargo test -p trout-check` and expect PASS, with all existing package-manager tests unchanged.
- [ ] **Step 5: Commit:** `feat(check): resolve registry dependencies through a backend seam`.

### Task 4: Shared own-code trust summary

**Files:**
- Create: `crates/trout-registry/src/summary.rs`
- Modify: `crates/trout-cli/src/publish_cmd.rs` (`derive_summary` at `:604` and its helpers), so it calls the shared function
- Test: `crates/trout-registry/src/summary.rs` unit tests, plus the existing `crates/trout-cli/tests/phase17_publish.rs`, which must stay green

**Interfaces:**
- Produces: `pub struct OwnSurface { pub effects: Vec<String>, pub ffi: Vec<String>, pub unverified: Vec<String> }`, sorted, with exactly #32's semantics: ambient effects only, non-`@test` own code, union over declarations, ownership taken from the `TrustAuditEntry.package` field.
- Produces: `pub fn own_surface(package_dir: &Path) -> Result<OwnSurface, RegistryError>`. It loads and checks in-process, as `derive_summary` does today.

- [ ] **Step 1: Write the failing tests:**
  - `own_surface_matches_publish_summary`: for the `pub-demo` fixture and the `trusted-extern` and `@unverified` fixtures from phase17, `own_surface` equals the `effects`, `ffi` and `unverified` that `trout publish --dry-run --json` reports.
  - `own_surface_excludes_dependency_entries`.
- [ ] **Step 2: Run** `cargo test -p trout-registry --features testkit summary` and expect FAIL.
- [ ] **Step 3: Move the logic.** `derive_summary` keeps the hashes and proof counts and calls `own_surface` for the three lists.
- [ ] **Step 4: Run** `cargo test -p trout-registry --features testkit` and `TROUT_CVC5=<stub> cargo test -p trout-cli --test phase17_publish`, and expect PASS. The stub is a script that prints `This is cvc5 version 1.3.2 [stub]`.
- [ ] **Step 5: Commit:** `refactor(registry): share the own-code trust summary between publish and consume`.

### Task 5: Registry backend implementation (`trout-registry::consume`)

**Files:**
- Create: `crates/trout-registry/src/consume.rs`
- Modify: `crates/trout-registry/src/lib.rs`
- Modify: `crates/trout-registry/src/client.rs`, which gains the `import_from_dir` described below
- Test: `crates/trout-registry/tests/consume.rs`, built on testkit fixture feeds served through `DirTransport`

**Interfaces:**
- Consumes: `RegistryBackend`, `RegistryVersion`, `RegistryRelease`, `DeclaredSurface` and `RegistryPin` (Tasks 2–3). Also `extract_tar`, `ArchiveLimits::DEFAULT`, `compute_tree_merkle_hash`, `validate_no_build_scripts`, and `RegistryClient::{resolve, release, verify_locked, fetch_blob}`.
- Produces:
  ```rust
  pub struct ConsumeConfig { pub cache_dir: PathBuf, pub origins: Vec<Box<dyn Transport>>,
                             pub offline: bool, pub vendor_feed: Option<PathBuf> }
  pub struct RegistryConsumer { /* client behind a Mutex, config */ }
  impl RegistryConsumer {
      pub fn new(anchor_root: &[u8], anchor_sig: &[u8], cfg: ConsumeConfig) -> Result<Self>;
  }
  impl trout_check::pkg::registry::RegistryBackend for RegistryConsumer { … }
  ```
  `RegistryClient::import_from_dir(&mut self, feed_dir: &Path) -> Result<ImportReport>` does the following:
  - verifies the root chain, `registry.json`, version lists, records, bundles and blobs, exactly as online, except that expiry is not checked;
  - stores the verified copies;
  - skips documents older than the state, which is not an error;
  - refuses tampered or unsigned documents.
- `materialize`, in order:
  1. Take `registry/.lock`, an exclusive create-new lock file waited on with a bounded retry.
  2. If `src/<dir>` exists, return it. It is immutable.
  3. Otherwise `fetch_blob` into the blob store (atomic rename).
  4. `extract_tar` into `staging/<unique>` with root `<name>-<version>`.
  5. Reject build scripts.
  6. Check that the tree hash equals `record.source_tree_hash`.
  7. Check that the manifest name and version, and the dependency edges as `(name, req)` set equality, equal the record.
  8. If `proof_manifest` is declared, fetch it, check its digest and store it.
  9. Rename staging into `src/<dir>`.
  10. On any failure, remove staging and return an error naming the package and field.
- `release` with `Some(pin)` uses `verify_locked`. A mismatch is an error naming the field.

- [ ] **Step 1: Write the failing tests:**
  - `materialize_accepts_fixture_release`.
  - `changed_archive_byte_fails_and_leaves_no_staging`.
  - `stripped_declared_bundle_fails` and `modified_declared_bundle_fails`.
  - `wrong_signer_fails`: the record is signed by an identity outside the owners.
  - `modified_dependency_edge_fails`: the record's edges differ from the archive manifest.
  - `tree_hash_mismatch_fails`.
  - `revoked_locked_version_fails`.
  - `yanked_locked_version_materializes`.
  - `concurrent_materialize_shares_cache`: two threads, one source dir, no staging left behind.
  - `import_from_dir_offline_then_materialize`: import a fixture feed copy, set offline with no origins, and confirm the release resolves and materializes.
  - `import_skips_older_vendored_root`: the state already holds root 2, the vendored copy holds only root 1, and the import is OK with root 2 still current.
  - `cold_and_cached_give_same_result`.
- [ ] **Step 2: Run** `cargo test -p trout-registry --features testkit --test consume` and expect FAIL.
- [ ] **Step 3: Implement `consume.rs` and `import_from_dir`.**
- [ ] **Step 4: Run** `cargo test -p trout-registry --features testkit` and expect PASS.
- [ ] **Step 5: Commit:** `feat(registry): verified registry backend with blob store, staging and source cache`.

### Task 6: CLI wiring, record comparison and locked builds

**Files:**
- Create: `crates/trout-cli/src/registry_backend.rs` (the embedded anchor, origin selection and the backend factory)
- Modify: `crates/trout-cli/src/main.rs` (`check`, `verify`, `build`, `run`, `test`, `query` and `spec lock` build their `ResolveOptions` around `:592` and `:803`) and `crates/trout-cli/src/pkg_cmd.rs` (`add` `:61`, `update` `:471`, `fetch` `:596`, `vendor` `:684`), so each sets `ResolveOptions.registry`
- Create: `crates/trout-cli/tests/phase19_registry.rs`, with fixture feeds written by `trout-registry` testkit into a temp dir and passed through `TROUT_REGISTRY_ORIGIN=<dir>`

**Interfaces:**
- Produces: `pub fn registry_backend(cache_dir: &Path, offline: bool, vendor_feed: Option<&Path>) -> Result<Arc<dyn RegistryBackend>, String>`. It uses `include_bytes!("../../../registry/trout-public/1.root.json")` and the `.sig`.
- Produces: test-only `TROUT_REGISTRY_ANCHOR_DIR`, which overrides the embedded anchor so fixture roots can be used. It is compiled only under `cfg(debug_assertions)`, so release builds always use the embedded anchor.
- Produces: `pub fn compare_with_record(pkg: &str, dir: &Path, declared: &DeclaredSurface) -> Result<(), Diagnostic>`. It calls `own_surface` from Task 4 and fails on any difference in `effects`, `ffi` or `unverified`, naming the package, the field, and the expected and actual values.
- Runs after the checker loads the workspace, for every registry package, in every command that loads one.

- [ ] **Step 1: Write the failing tests:**
  - `fetch_resolves_fixture_registry_dep_and_writes_lock_v2`.
  - `build_locked_uses_lock_pins`.
  - `inconsistent_effect_summary_fails_on_cold_and_cached`: the record says no `Net`, the code uses `Net`, and the lock is unchanged.
  - `locked_build_with_dead_origin_and_warm_cache`: after a fetch, set `TROUT_REGISTRY_ORIGIN` to an `https://` URL that refuses connections, then run `build --locked`, which must pass.
  - `release_build_ignores_anchor_override`: this asserts that the cfg gate exists, as a unit test on the factory.
- [ ] **Step 2: Run** `cargo test -p trout-cli --test phase19_registry` and expect FAIL.
- [ ] **Step 3: Implement the factory, the wiring and the comparison.**
- [ ] **Step 4: Run** `cargo test -p trout-cli --test phase19_registry` and `cargo test -p trout-cli --test phase14_pkg`, and expect PASS.
- [ ] **Step 5: Commit:** `feat(cli): resolve, materialize and compare registry packages`.

### Task 7: Acceptance with local verification and atomic writes

**Files:**
- Modify: `crates/trout-cli/src/pkg_cmd.rs` (`add`, `update`, `fetch`)
- Modify: `crates/trout-check/src/pkg/workspace.rs` (lock write at `:679-684`), so the lock write can be deferred to the caller
- Test: `crates/trout-cli/tests/phase19_registry.rs`

**Interfaces:**
- Produces: `add`, `update` and `fetch` (when not `--locked`) resolve with `write_lock = false`, then materialize, check and compare (Task 6), then run the local verifier on every obligation of every newly selected or changed registry package, and only then write `trout.lock` (and `trout.toml` for `add`) by atomic replace.
- A verification result of `unknown` or `refuted` fails, naming the package, module, symbol and obligation.
- A missing cvc5 fails with the existing cvc5-missing diagnostic plus `required to verify registry package <name>`.

- [ ] **Step 1: Write the failing tests:**
  - `add_refuted_obligation_changes_nothing`: the fixture package has a false `ens`. `trout.toml` and `trout.lock` are byte-identical afterwards.
  - `add_without_cvc5_when_needed_fails`: use `TROUT_CVC5=/nonexistent` and a fixture whose obligation needs Tier 1. Mirror the existing skip pattern when the test environment can't make an obligation need cvc5.
  - `fetch_verifies_then_writes_lock`.
  - `update_failure_keeps_old_lock`.
  - `verify_locked_verifies_registry_obligations_locally`: `trout verify --locked` reports every registry package obligation as verified locally. A fixture whose record claims proved obligations while the code holds a refuted one fails.
- [ ] **Step 2: Run** the tests and expect FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test -p trout-cli --test phase19_registry` and expect PASS.
- [ ] **Step 5: Commit:** `feat(cli): verify registry packages locally before accepting them`.

### Task 8: Grant review and grant flags (Option B)

**Files:**
- Create: `crates/trout-cli/src/grants.rs` (the review model, text and JSON output, and flag parsing)
- Modify: `crates/trout-cli/src/pkg_cmd.rs` (flags on `add` and `update`)
- Modify: `crates/trout-check/src/pkg/edit.rs` (writing `allow_effects`, `[capabilities]` and `[trust]`)
- Test: `crates/trout-cli/tests/phase19_registry.rs`

**Interfaces:**
- Produces: `pub struct GrantReview { pub packages: Vec<ReviewedPackage>, pub missing: Vec<MissingGrant> }`.
  - `ReviewedPackage` holds `name`, `version`, `effects`, `ffi`, `unverified` and publisher-claimed proof counts.
  - `MissingGrant` holds `package`, `kind` (`Effect(String)`, `Ffi` or `Unverified`) and `path: Vec<String>`, the dependency path from the root.
- The review is computed from `DeclaredSurface`s after MVS and **before** materialize, so it fetches no archives.
- Text output ends with the exact line `re-run with: trout add <spec> --allow <pkg>:<Effect> … --trust-ffi <pkg> …` (or `trout update <pkg> …`). The `--json` output carries the same model.
- Flags: `--allow <pkg>:<Effect>`, `--trust-ffi <pkg>` and `--trust-unverified <pkg>`, each repeatable. The grant set must cover `missing` exactly or exceed it. Otherwise the command is refused with the review and writes nothing.

- [ ] **Step 1: Write the failing tests:**
  - `add_needing_net_prints_review_and_changes_nothing`: the output contains `trout-http`, `Net`, the path `app → trout-http` and the `re-run with:` line.
  - `add_with_allow_flag_writes_grant_and_succeeds`: `allow_effects = ["Net"]` appears on the dependency.
  - `transitive_net_escalation_refused_with_path`: `a → b → c`, where `c` uses `Net`. The review shows `app → a → b → c`, and the grant goes to `[capabilities] c`.
  - `partial_grant_refused`.
  - `unapproved_ffi_refused` and `unapproved_unverified_refused`.
  - `update_needing_new_grant_keeps_lock_and_suggests_update_flags`.
  - `review_json_matches_text`.
  - `signing_never_adds_a_grant`: a record whose `effects` is empty while the code uses `Net` fails through the Task 6 comparison, not through a grant.
- [ ] **Step 2: Run** the tests and expect FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the tests and expect PASS.
- [ ] **Step 5: Commit:** `feat(cli): review registry grants and grant them explicitly`.

### Task 9: Vendoring and offline

**Files:**
- Modify: `crates/trout-check/src/pkg/workspace.rs` (`vendor_workspace` at `:751` and `load_vendor_index` at `:1084`), adding registry fields to `vendor.toml`
- Modify: `crates/trout-cli/src/pkg_cmd.rs` (`vendor`) and `crates/trout-cli/src/registry_backend.rs`, so `--offline` imports `vendor/registry/trout-public/` and then runs the client offline
- Test: `crates/trout-cli/tests/phase19_registry.rs`

**Interfaces:**
- Produces: `trout vendor` writes `vendor/registry/trout-public/` in feed layout. It contains:
  - the root chain up to the client's current root;
  - `registry.json` and its `.sig`;
  - the used version lists and their `.sig` files;
  - the used `releases/<name>/<version>.json` and `.sigstore.json` files;
  - the used `blobs/sha256/<aa>/<hex>`.

  It uses relative blob paths only.
- Produces: `vendor.toml` registry entries gain `registry_id`, `record_sha256` and `archive_sha256`.
- Revocation output: offline commands print `revocations as of root <n> (<date>)`. `<n>` is the newest root available locally.

- [ ] **Step 1: Write the failing tests:**
  - `vendored_offline_clean_machine`: vendor, then copy the project to a fresh dir with `TROUT_CACHE_DIR` pointing to an empty dir and `TROUT_REGISTRY_ORIGIN` pointing to a refused `https://` URL. `fetch --locked --offline`, `verify --locked --offline` and `build --locked --offline` all succeed.
  - `vendored_tampered_archive_fails_offline`.
  - `vendored_stripped_bundle_fails_offline`.
  - `offline_reports_root_age`.
  - `newer_cached_root_wins_over_vendored`: the revocation in root 2 is in the cache, and the vendored root is 1. The revoked locked version fails offline.
- [ ] **Step 2: Run** the tests and expect FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the tests and expect PASS.
- [ ] **Step 5: Commit:** `feat(cli): vendor signed registry metadata for offline verification`.

### Task 10: Publishing and admitting packages with registry dependencies

**Files:**
- Modify: `crates/trout-cli/src/publish_cmd.rs`, removing the "requires registry resolution (#33)" refusal at `:525-537`. The gates resolve through the backend.
- Modify: `crates/trout-cli/src/registry_cmd.rs` (`admit`), adding `--feed` as the origin for dependency resolution
- Modify: `crates/trout-registry/src/publish.rs`. `build_record` and `rewrite_manifest` emit registry `dependencies` with `registry_id` and `req` as written.
- Test: `crates/trout-cli/tests/phase17_publish.rs` and `crates/trout-registry/tests/admission.rs`

**Interfaces:**
- `trout publish --dry-run`, `--stage-only` and the gate job resolve registry dependencies with `TROUT_REGISTRY_ORIGIN` or the default. Every gate sees the resolved graph. The publisher's own `trout.toml` grants apply.
- `trout registry admit --feed DIR … --gates static` resolves registry dependencies offline from `DIR` (the index's checked-out `feed/`) with no network.
  - A dependency that is unlisted, yanked-only or revoked rejects the release (exit 1, status `rejected_static`).
  - An IO or resolution infrastructure failure is exit 3, `error`.
- Admission compares the candidate record's `dependencies` with the archive manifest, as in Task 5.

- [ ] **Step 1: Write the failing tests:**
  - `dry_run_with_registry_dep_passes`: package `b` depends on `c`, and `c` is in a fixture feed.
  - `record_lists_registry_dependency`.
  - `admit_b_after_c_admitted`.
  - `admit_b_rejected_while_c_missing`.
  - `admit_b_rejected_when_c_only_yanked`.
  - `admit_uses_no_network`: `TROUT_REGISTRY_ORIGIN` points to a refused `https://` URL, and admission still succeeds from `--feed`.
- [ ] **Step 2: Run** the tests and expect FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `TROUT_CVC5=<stub> cargo test -p trout-cli --test phase17_publish` and `cargo test -p trout-registry --features testkit --test admission`, and expect PASS.
- [ ] **Step 5: Commit:** `feat(registry): publish and admit packages with registry dependencies`.

### Task 11: Docs, changelog, full checks and PR

**Files:**
- Modify:
  - `docs/registry-v0.3.md`: a new section "Consuming packages" covering resolution, acceptance per command, compared fields, the cache layout, offline and revocation, vendor layout and the diagnostic codes;
  - `docs/book/src/packages-and-workspaces.md`: registry dependencies, grant review and flags, vendor;
  - `docs/spec-v0.2.md`: lock v2 fields, or a pointer to where the lock is specified;
  - `CHANGELOG.md`.
- Test: the full suite.

- [ ] **Step 1: Write the docs.** Do not reference PRD or FRD items.
- [ ] **Step 2: Run the full checks:**
  - `cargo fmt --all -- --check`
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo test --workspace`. Only the known cvc5-dependent failures are allowed (`reactor`, `phase18_async_poly_cross_link`), and each must also fail on main.
  - `cargo deny --locked check advisories bans licenses`
  - `python3 -B ci/test_quality.py`, `python3 ci/quality.py` and `python3 -B ci/test_cli.py`
- [ ] **Step 3: Commit** `docs(registry): document consuming registry packages`, then push the branch and open a non-draft PR with `Closes #33`. Wait for CI and report the result.
- [ ] **Step 4 (after merge, with the maintainer's approval):** open a trout-index PR that bumps `toolchain.txt` to the merge commit and passes `--feed` to the admit legs, if the admit invocation needs changing. Then run the live check: `cargo test -p trout-registry --test live_feed -- --ignored`.
