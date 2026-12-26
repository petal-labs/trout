# Package Publishing and Self-Service Registry Admission

This document captures the architectural decisions behind `trout publish`, `trout registry`, and the self-service admission pipeline hosted in [`petal-labs/trout-index`](https://github.com/petal-labs/trout-index). It builds on the wire format and trust model in [registry-sparse-index.md](registry-sparse-index.md) and [docs/registry-v0.3.md](../registry-v0.3.md).

## Intent

A package maintainer should be able to preview exactly what will ship (`trout publish --dry-run`) and publish those tested bytes simply by pushing a Git tag. Publishing is designed to be **low friction on both sides**: no long-lived registry tokens or manual review queues for publishers, and no routine manual work for the registry operator.

Security comes from keyless Sigstore signatures bound to each package's own workflow, a public transparency log, strict isolation of the online index key from untrusted package code, immutable versions, and full consumer-side re-verification (see [registry-resolve-lock.md](registry-resolve-lock.md)).

## Security Invariants

- Private root keys and the online index key are never printed, committed, or exposed to any job that executes package code.
- No release becomes selectable in the index without passing independent admission checks.
- Publisher identities are repository- and workflow-specific; one repository cannot mint a signature matching another repository's owner pattern.
- Nothing is ever deleted from the feed and no `(name, version)` pair is ever reused.

## Architecture Decisions & Tradeoffs

### Self-Service Trusted Publishing vs. Root-Curated Owners

Three models for package ownership and submission were considered:

1. **Self-service trusted publishing with polling admission (chosen):** Modeled after PyPI Trusted Publishers. Package names are first-come, first-served with an operator dispute/takedown process. New packages require no human approval and no offline root signature; the operator only intervenes for disputes, abuse, revocations, and root renewal.
2. **Offline root ownership with batched approval (rejected):** Requires offline root quorum signatures for every new package, creating unsustainable operational friction.
3. **Per-package root ownership plus PR submission with tokens (rejected):** Highest friction for both publishers and operators while reintroducing long-lived credentials.

### Ownership Placement: Index-Signed with Root Overrides

To enable self-service publishing without exposing offline root keys, per-package ownership lives in index-signed version lists rather than `root.json`:

- `IndexDoc` (`index/<prefix>/<name>.json`, signed by the index key) carries `owners: [Authorization]` (each `{kind, identity, issuer, not_before, not_after}`).
- `root.json`'s `owners` map acts as **authoritative overrides**: if the root specifies owners for a package, the index document's owners are ignored. Root overrides handle ownership transfers, disputes, and takedowns.
- **Client tamper detection (TOFU on owners):** Clients remember the accepted owner set per package in local state. If an index document changes owners without a root override, returning clients reject it as tampered. Closing an existing window by setting `not_after` is permitted; adding or replacing an owner without a root override is not.
- **Explicit tradeoff:** If the online index key leaks, an attacker could claim unclaimed names or alter owners for *fresh* clients that have never seen a package. Returning clients detect owner changes, existing `trout.lock` files pin exact `record_sha256` and `archive_sha256` digests, every release remains auditable in Rekor, and offline root keys can revoke releases, override owners, and rotate the index key.

### Dedicated Registry Repository and Privilege Separation

Admission runs in a dedicated public repository (`petal-labs/trout-index`) serving the static feed over GitHub Pages rather than relying on publisher-only checks. Responsibilities are strictly partitioned:

| Party | Holds | Responsibility |
| --- | --- | --- |
| **Package repo** | GitHub OIDC (`id-token: write`) in its sign job only | Runs local gates, signs the release record with Sigstore, attaches artifacts to its own GitHub Release |
| **Registration workflow** | Repo `GITHUB_TOKEN` (limited to `registrations/` and issues) | Validates issue-form name claims and records pending claims |
| **Intake & admission workflows** | No secrets | Polls registered repos, re-verifies signatures/authorization, re-runs static gates and tests in separate jobs |
| **Apply & refresh workflows** | Online index key (`index` environment) | Serialized: re-verifies inputs, writes feed files, signs metadata, deploys Pages |
| **Root key holders** | Offline *t*-of-*n* Ed25519 root keys | Rare governance: owner overrides, emergency revocations, index key rotation, root renewal |

### Publisher Identity (Why Signing Cannot Use a Reusable Workflow)

Fulcio records the *called* workflow path in the certificate SAN when a GitHub reusable workflow is invoked, which would collapse every package onto the same signing identity. Therefore:

- The **sign job always lives directly in the package repository's own workflow file** (`.github/workflows/publish.yml`), generated via `trout publish --init-workflow`.
- The authorized identity has the form `https://github.com/<owner>/<repo>/.github/workflows/publish.yml@refs/tags/v*` with issuer `https://token.actions.githubusercontent.com`.
- Non-signing gate steps may be shared via composite actions, while the sign job itself runs no package code.

## End-to-End Lifecycle

### 1. Registration (Once per Package)

1. A maintainer submits a package registration claim specifying package name, repository, and workflow file path.
2. Automated validation checks canonical naming syntax, reserved names, collisions/confusables against existing or pending names, and that the target repository is public.
3. On success, a pending claim is recorded under `registrations/<name>.json`.
4. Pending claims do not grant ownership by themselves; ownership is established only when the first release signed by that repository's workflow passes admission. Unfulfilled pending claims expire after 30 days.

### 2. Publishing and Independent Admission

1. **Tag push:** Maintainer pushes tag `v<version>` matching `trout.toml`.
2. **Package gate job (no credentials):** Runs `trout publish --dry-run --json --out dist/` (format, check, verify, test, deterministic archive, release record) and uploads `dist/`.
3. **Package sign job (`id-token: write`, runs no package code):** Recomputes archive digest against the record, signs the record bytes with `cosign sign-blob --bundle`, verifies the bundle with `trout registry verify-release`, and creates the GitHub Release attaching `<name>-<version>.tar`, `<name>-<version>.record.json`, and `<name>-<version>.sigstore.json`.
4. **Index intake:** Periodically polls registered repositories using conditional requests and queues unlisted candidate releases.
5. **Admission (no secrets, split into two isolated jobs):**
   - **Static verification job (no package code executes):** Downloads the three release files, runs `trout registry admit` (Sigstore verification, authorization against root overrides / index owners / pending claim, record-to-archive consistency, SemVer rules, safe archive unpacking), runs `fmt --check`, `check --strict`, `verify --strict`, and compares derived values (`effects`, `ffi`, `unverified`, `source_tree_hash`, `spec_closure_hash`, `proof_counts`) against the signed record.
   - **Test job (fresh runner):** Runs `trout test` on the extracted archive. Package code executes only here and cannot forge static verification results or access any secret.
6. **Serialized apply (`index` environment, non-cancellable concurrency group):** Re-verifies signatures and authorization independently (never trusting admission outputs beyond pass/fail), writes immutable blob and release files, updates the version list (recording the initial owner from the pending claim on first release), increments `registry.json` generation, and publishes atomically via a fast-forward commit before deploying Pages.
7. **Rejections:** Admission failures are recorded in `rejections/` so identical failing bytes are not retried endlessly; pushing new bytes for an unlisted version retries cleanly.

### 3. Self-Service Yanks

Because an external index repository cannot query write-permission lists on arbitrary third-party GitHub repositories without a GitHub App, yank authority is proven through the package repository's default branch:

- `trout publish --yank <version> --reason "<text>"` (and `--unyank <version>`) updates `.trout/yanks.toml` in the package repository; committing and pushing to the default branch signals intent.
- Index intake detects changes to `.trout/yanks.toml` and queues an `apply` run that signs the updated version list without deleting any blobs or releases.
- Operator-initiated yanks (for abuse or security) go through reviewed PRs in `trout-index`; severe compromises use offline root revocations.

### 4. Metadata Freshness and Crash/Concurrency Safety

- `registry.json` expires after 7 days and version lists after 30 days. A scheduled `refresh` workflow (sharing `apply`'s concurrency group and running no package code) re-signs documents past half their lifetime with `generation + 1`.
- `apply` stages updates and validates the resulting feed end-to-end with `RegistryClient` over `DirTransport` before committing. Conditional generation checks locally and fast-forward-only pushes remotely prevent concurrent overwrites.
- Re-applying an already-listed `(name, version)` with an identical `record_sha256` is an idempotent no-op; a conflicting digest for an existing version is a hard error.
- `trout registry admit` distinguishes domain rejections (exit `1`, `status: "rejected"`) from transient/infrastructure faults (exit `3`, `status: "error"`, safe to retry).

## Deterministic Archives and Manifest Rewriting

- **Archive format:** Uncompressed POSIX ustar (`<name>-<version>.tar`) generated in-tree with sorted entries under `<name>-<version>/`, normalized modes (`0644`/`0755`), `uid`/`gid` `0`, empty owner names, `mtime` `0`, and regular files/directories only. Identical source trees produce byte-identical archives across hosts.
- **Strict allowlist:** Includes only the rewritten `trout.toml`, `.tr` files covered by the source tree hash, and top-level `README*`, `LICENSE*`, `NOTICE*`, and `CHANGELOG*`. Symlinks, path escapes, case-folding collisions, and archives exceeding 64 MiB are rejected (`E0519`).
- **Manifest rewriting:** Workspace-inherited and path dependencies carrying a version are rewritten to registry dependencies; machine-local `path`-only and `git` dependencies (including dev-dependencies) and `[workspace]` tables are rejected at publish/admission time (`E0520`).
- **Toolchain pinning:** `trout-index` pins only the Trout commit (`trout_commit=`) in `toolchain.txt`; an old `cvc5=` line is accepted and ignored. The verifier profile (`tier0;<policy>`) is not pinned: it is derived by the pinned trout. Admission requires the release record's `toolchain` and `verifier_profile` to match the values the pinned trout derives so derived hashes and proof counts are reproducible.

## Operator Tooling (`trout registry`)

| Subcommand | Credential | Role |
| --- | --- | --- |
| `keygen --out FILE` | Writes `0600` private key (`E0521` if permissions are too open) | Root holders & operators |
| `root new \| sign \| check` | Local offline root keys | Root chain creation & double-signed rotation |
| `init --feed DIR --key FILE` | Index key | Bootstraps a new feed's generation-1 `registry.json` |
| `verify-release` | None | Verifies a release record + Sigstore bundle |
| `register-check` | None | Validates package name claims |
| `admit` | None | Runs offline admission verification against a local feed |
| `apply` / `refresh` | `TROUT_INDEX_KEY` | Conditionally updates and re-signs feed metadata |
| `generation` / `expired-claims` / `yanks` | None | Feed inspection and housekeeping |
