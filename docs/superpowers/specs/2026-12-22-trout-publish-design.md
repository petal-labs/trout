# `trout publish` and registry admission — design (#32)

Part of #18 (Phase 17, v0.3.0). Builds on the protocol in #31 (`docs/registry-v0.3.md`,
`crates/trout-registry`).

## Intent

A maintainer can see exactly what will ship (`trout publish --dry-run`), then publish
those tested bytes through an authorized workflow. Nothing reaches consumers unless an
independent admission run has re-checked the exact archive, and nothing can be
overwritten, partially exposed or slipped in around admission.

This issue delivers the real `trout:public` feed in `petal-labs/trout-index` and an
end-to-end public release of a demo package, not just a local simulation.

## Goals

- Deterministic archives: identical inputs give identical bytes.
- `trout publish --dry-run [--json]` lists files, dependencies, capabilities, trust
  requirements, digests and gate results without publishing.
- Gates (fmt, check, verify, test) run on the staged archive contents, in the
  publisher's workflow and again, independently, at admission.
- Untrusted package code never runs in a job that holds signing or index credentials.
- Results are bound to the exact archive digest; a substituted artifact fails.
- Index updates are serialized and conditional; versions are immutable; a version is
  listed only after every object it references is in place and verifies.
- Audited yanks that never delete artifacts or allow version reuse.
- A complete publish demonstrated twice: against a local static feed in CI (fixture
  Sigstore), and for real (production Sigstore, GitHub Actions) from
  `petal-labs/trout-hello` into `petal-labs/trout-index`.
- Documentation: the initial reviewed publisher list, first-publication approval and
  yank steps.

## Non-goals

- Registry dependency *resolution*, lockfile pins, install-time verification and vendoring
  (#33). #32 only adds the manifest syntax for version dependencies and publishes it.
- Bundled Alethe proofs (blocked on #30). Records publish `proof_manifest: null`.
- `trout info` (#34), search catalog generation and `trout search` (#35).
- Stable custom domain, Release-asset blob routing, second origin and migration (#36).
- The final root key ceremony (see "Root keys").

## Anti-goals (failure even if it "works")

- A private root key, or the online index key, ever printed, written to the repo, sent
  through an agent or placed where package code runs.
- Any path where a release becomes selectable without passing admission.
- Authorizing a publisher identity that other repositories can also obtain.

## Decisions made with Erik

1. **Admission topology: a dedicated public registry repo now** (option B), named
   `petal-labs/trout-index` (created 2026-12-22, public, empty). It serves the feed via
   GitHub Pages and holds the online index key in a protected environment.
2. **Root keys: provisional real root now, rotated before v0.3.0.** Erik generates a
   2-of-3 Ed25519 root locally; root 1 expires in about 6 months. Before v0.3.0 ships
   (with #36), a ceremony root replaces it through #31's double-signed rotation.
3. **Demo package: new minimal repo `petal-labs/trout-hello`.** One function with a
   contract and a test. Its own workflow becomes the authorized publisher identity.
4. **Review policy: submission-only PRs auto-merge; everything else needs Erik.** A PR
   that only adds files under `submissions/` merges automatically once admission passes.
   Any other change (`.github/`, `policy/`, `feed/`, `toolchain.txt`, `yanks/`, docs)
   requires Erik's approval, enforced by CODEOWNERS plus branch protection
   ("require review from code owners"). Backstop: `apply` refuses to process a merge
   whose diff against the previous `main` touches anything outside `submissions/` in
   the same commit as a submission. This closes the hole where `pull_request` runs the
   PR's own `admission.yml`.
5. **Yanks: a reviewed PR from the package owner or a `trout-index` maintainer.** The
   PR adds `yanks/<name>/<version>.json` with a reason. It needs Erik's review, and
   `apply` turns it into a signed version-list change. The audit trail is git history
   plus `yank_reason` in the signed version list. Unyank uses the same path. No second
   signing flow.

## Approaches considered

- **Admission location.** (A) workflows in this repo against a local feed with a test
  key; (B, chosen) a real registry repo with real keys and production Sigstore;
  (C) publisher-only admission that trusts the publisher's gate results — rejected
  because the issue requires independent enforcement.
- **Root custody.** (A, chosen) provisional root, rotate later; (B) full ceremony now —
  blocks all end-to-end work on people/hardware; (C) a `trout:staging` registry ID —
  `trout-index` would not really be the public feed.
- **Demo package.** (A, chosen) `trout-hello`; (B) a real Phase 19 package — pulls that
  work forward; (C) a package inside `petal-labs/trout` — makes the compiler repo a
  publisher.

## Architecture

Three parties, matching #31's roles:

| Party | Holds | Does |
|---|---|---|
| Package repo (`trout-hello`) | GitHub OIDC (`id-token: write`) in its signing job only | builds, gates, signs the release record, attaches files to its own GitHub Release, opens a submission PR |
| `trout-index` PR checks | nothing | re-verifies signature and authorization, rebuilds, re-runs all gates on the exact archive |
| `trout-index` main job | index key (environment secret) | serialized: re-verifies, copies objects into the feed, signs version list + `registry.json`, publishes Pages |
| Root key holders (Erik) | 2-of-3 offline root keys | sign root versions: owners, index keys, Sigstore trust, reservations, revocations |

### Flow

1. `trout publish --dry-run --json` (anywhere): stage the archive, run gates, print the
   report. No network, no signing.
2. Package workflow, job **gate** (no credentials): `trout publish --dry-run --json
   --out dist/`; uploads `dist/` (archive, unsigned record, report) as a workflow artifact.
3. Package workflow, job **sign** (`id-token: write`, `contents: write`, runs no package
   code): downloads the artifact, recomputes the archive digest and checks it matches the
   record; signs the record bytes with `cosign sign-blob --bundle` (pinned cosign ≥ 3.0.4,
   default signing config ⇒ v0.3 bundle on Rekor v1, which #31's verifier accepts);
   verifies the bundle with `trout registry verify-release` before going further; attaches
   archive, record and bundle to the package's GitHub Release `v<version>`; opens a PR on
   `trout-index` adding `submissions/<name>/<version>.json` (name, version, record and
   archive SHA-256, and the three download URLs).
4. `trout-index` **admission** (`pull_request`, no secrets): fetches the three files,
   checks digests against the submission, runs `trout registry admit` (Sigstore
   verification + authorization against the current root, record/archive consistency,
   name and version rules, version not already listed, archive unpacks safely), then
   extracts and re-runs the same gates as `--dry-run` and compares the derived summary
   (effects, FFI, unverified, proof counts, tree and spec hashes) with the signed record.
   Any difference fails admission.
5. Merge to protected `main`. Required check: admission. Submission-only PRs auto-merge
   (decision 4). A first publication cannot pass admission until the root names an owner;
   see "First publication".
6. `trout-index` **apply** (`push` to main, environment `index` holding the key,
   `concurrency: index-apply`, never cancelled): runs `trout registry apply`, which
   re-verifies the submission (never trusts the PR job), writes blob and release files,
   then rewrites the package's version list and `registry.json` with generation + 1, all
   in one commit; pushes fast-forward only (a moved `main` aborts and retries from the
   new state); deploys Pages. The submission file is removed in the same commit.

Direct uploads cannot bypass admission: a record that no index lists is not selectable,
and only `apply` holds the index key.

### Crash and concurrency safety

- `apply` builds the new feed tree in a staging directory, verifies the whole result with
  the #31 client (`RegistryClient` over `DirTransport`: the new version resolves, every
  referenced object fetches and matches), then commits. Git commit + fast-forward push is
  the atomic publish step; Pages deploys only committed trees.
- Generation check: `apply` refuses if `registry.json`'s generation is not the one it read
  (conditional write); the git fast-forward rule enforces the same on the remote.
- Existing `name@version` with the same record digest ⇒ no-op success (safe retry of
  identical bytes). Same version with a different digest ⇒ hard failure (no overwrite).
- Blob and release files are write-once: `apply` refuses to change any existing file under
  `blobs/` or `releases/`.

### Publisher identity (important constraint)

Fulcio puts the *called* workflow in the SAN when a reusable workflow is used. If the
signing job lived in a reusable workflow in `petal-labs/trout`, every repository calling
it would share one SAN and #31's owner check (SAN + issuer) could not tell them apart.
Therefore **the signing job lives in the package repo's own workflow file**; the
authorized identity is
`https://github.com/petal-labs/trout-hello/.github/workflows/publish.yml@refs/tags/v*`
with issuer `https://token.actions.githubusercontent.com`. Gate steps may be shared via a
reusable workflow or composite action because they hold no credentials.
`trout publish --init-workflow` writes the template.

## `trout publish`

```
trout publish --dry-run [--json] [--out DIR] [--manifest PATH] [-p PKG]
```

`--dry-run` is required in v0.3: the publish itself happens in CI as above. Omitting it
prints how to publish. Report fields: package, version, registry, file list with sizes,
dependencies (rewritten form), declared effects, FFI and `@unverified` flags, proof
counts, `source_tree_hash`, `spec_closure_hash`, archive SHA-256 and size, gate results,
and the unsigned record. JSON goes through the existing golden-snapshot schema tests.

### Archive

- Format: uncompressed POSIX ustar (`<name>-<version>.tar`), written in-tree (no new
  dependency). Uncompressed keeps byte-determinism independent of compressor versions.
- Entries sorted by path; prefix `<name>-<version>/`; mode 0644 (files) / 0755 (dirs);
  uid/gid 0, empty user/group names, mtime 0; regular files and directories only.
- File set is an **allowlist**: `trout.toml` (rewritten, below), every `.tr` file the
  tree hash covers, and top-level `README*`, `LICENSE*`, `NOTICE*`, `CHANGELOG*`.
  Everything else (credentials, `.env`, keys, `target/`, caches, `vendor/`, lockfiles,
  `proofs/` until #30) is excluded by construction. The dry run lists what was skipped at
  the top level so surprises are visible.
- Limits: max entries and max size (taken from #31/#33 consumer limits; the builder sets
  the numbers and documents them); refuse symlinks, path escapes and case-folding
  collisions.

### Manifest rewrite

- New dependency form `name = { version = "^1.2" }` (registry `trout:public` implied) —
  the `DependencySource::Registry` placeholder becomes real for parsing only.
- At publish: `workspace = true` and `path = "…"` dependencies that also carry `version`
  are rewritten to the registry form; a dependency with only `path` or `git` is rejected
  ("machine-local dependency"). `allow_effects` grants are kept. `[workspace]` sections
  are dropped. The rewritten manifest is what the archive and hashes use.

### Gates (same code path for dry run and admission)

On an extracted copy of the archive in a temp directory: `trout fmt --check <files>`,
`trout check --strict`, `trout verify --strict`, `trout test`. The extracted copy has no
path dependencies; registry dependencies cannot be resolved until #33, so **in #32 a
package with registry dependencies is refused by the gates with a clear "needs #33"
error**. `trout-hello` has no dependencies. Derived values (effects, flags, proof counts,
hashes) come from the same runs and fill the record.

## `trout registry` (operator tooling)

| Command | Who runs it | Credential |
|---|---|---|
| `keygen --out FILE` | root holders, operator | writes a 0600 private key file, prints the public key |
| `root new --policy FILE` / `root sign --key FILE` / `root rotate` | root holders | root keys, local only |
| `verify-release` | package sign job, anyone | none |
| `admit --feed DIR --submission FILE` | `trout-index` PR job | none |
| `apply --feed DIR --submission FILE` | `trout-index` main job | index key from env var `TROUT_INDEX_KEY` |
| `yank NAME@VERSION --reason TEXT` / `unyank` | owner or maintainer, writes a `yanks/` file for a reviewed PR | applied by `apply` |

The index key is generated by `keygen` on Erik's machine and stored with
`gh secret set --env index` piped from the file; the file is then deleted. Its public key
goes into root 1.

## `trout-index` repository layout

```
feed/                  # served by GitHub Pages at https://petal-labs.github.io/trout-index/
  root/1.root.json(.sig)
  registry.json(.sig)
  index/…  releases/…  blobs/sha256/…
submissions/           # pending PRs only; empty on main after apply
yanks/                 # pending yank requests; applied and removed by apply
policy/                # root policy sources (owners, reserved names) reviewed in PRs
.github/workflows/     # admission.yml, apply.yml, pages
PUBLISHING.md          # publisher list, first-publication approval, yank steps
```

Blobs live in the Pages tree for #32 (`blob_routes` default relative). Release-asset
routing is #36.

## First publication

1. Owner opens a PR on `trout-index` editing `policy/` to add the package, its workflow
   identity and issuer, `not_before`.
2. A reviewer checks the name (reserved, confusable), the repo, the workflow.
3. Root holders run `trout registry root rotate` locally to produce root N+1 (2-of-3
   signatures) and push it to the PR. Admission verifies the rotation.
4. After merge, versions from that workflow publish automatically.

Initial reviewed publisher list: `trout-hello` → `petal-labs/trout-hello` publish workflow.

## Root keys (provisional)

Root 1: 3 Ed25519 keys generated by Erik with `trout registry keygen`, threshold 2,
expiry ≈ 2027-06-30, index key threshold 1, Sigstore trust = production Fulcio
certificate chain, Rekor v1 public log key and origin, issuer
`https://token.actions.githubusercontent.com`. The builder fetches these trust values
from Sigstore's TUF repository and records their source. Root 1 is committed to
`trout-index` and copied into this repo (`registry/trout-public/1.root.json`) for #33 to
embed as the client anchor. Before v0.3.0, a ceremony root replaces it via rotation.

## Testing

- Unit: tar writer byte-exact golden; allowlist; manifest rewrite; machine-local reject.
- Determinism: publish the same tree twice, in different temp dirs, with shuffled file
  mtimes and permissions ⇒ identical bytes.
- Local end-to-end (CI, fixture Sigstore from the #31 testkit): dry run → sign → admit →
  apply into a directory feed → `RegistryClient` resolves the new version and fetches the
  archive.
- Failure cases: each failing gate; wrong workflow identity; wrong issuer; substituted
  archive; record that disagrees with derived summary; conflicting name/version;
  unowned name; identical retry is a no-op.
- Concurrency: two `apply` runs from the same base generation ⇒ exactly one wins, the
  other aborts cleanly; interrupted `apply` (failure injected after blobs, before index)
  ⇒ nothing selectable and the next run succeeds; an existing version never changes.
- Real: the first `trout-hello` v0.1.0 release goes through the real pipeline; a test in
  this repo verifies the published feed with the client (network test, opt-in).

## Toolchain pinning (builder call)

`trout publish` and `trout registry` are unreleased, so no job can download them yet.
`trout-index` pins one trout commit in `toolchain.txt` (and the cvc5 version), changed
only by a reviewed PR. Every job (the package gate and sign jobs, admission, apply,
refresh) builds trout from that commit with a cache. The record's `toolchain` is
`trout <version>+<commit>`, and `verifier_profile` names the cvc5 version, rlimit and
verifier policy hash. Admission requires both to equal its own pinned values exactly. The
verifier is deterministic under the rlimit, so a mismatch in proof counts or hashes is a
hard failure, never a tolerance. After v0.3.0 the pin can point at a release archive.

## Metadata freshness (builder call)

`registry.json` expires after 7 days and version lists after 30. A scheduled `refresh`
workflow on `trout-index` runs daily. It holds the index key, uses the same
`concurrency: index-apply` group and runs no package code. It re-signs any document within
half its lifetime of expiry, using `trout registry refresh` with generation + 1. Without
it, the feed would stop working if nobody published for a week.

## Sigstore format drift (builder call)

As of 2026-12, cosign ≥ 3 writes v0.3 bundles and its default signing config lists only
Rekor v1. If Sigstore moves the default to Rekor v2, `verify-release` fails closed in the
sign job, before anything is submitted. Supporting Rekor v2 would then be a protocol
change and a separate issue, not a silent fallback.

## Left to the builder

- Exact archive limits, JSON field names, error codes (continue the registry range after
  E0518 for new registry errors; CLI publish errors follow trout-cli conventions).
- Whether gate steps are shared through a reusable workflow or a composite action.
- Exact CODEOWNERS paths and the auto-merge mechanism (for example, a workflow that
  enables auto-merge only for submission-only PRs).
- How the submission PR is opened from `trout-hello` (requires a token with PR access to
  `trout-index`; prefer a GitHub App or fine-grained PAT that Erik creates — no signing
  power, admission re-verifies everything).
- Policy file format for `policy/`.

## What Erik will need to do

1. Create `petal-labs/trout-hello` (or approve `gh repo create`).
2. Run `trout registry keygen` three times for root keys and once for the index key;
   set the index key as a `trout-index` environment secret.
3. Sign root 1 (and later root rotations) with two of the three root keys.
4. Create the token used to open submission PRs. Set branch protection on
   `trout-index` `main`: required admission check, required code-owner review, and
   auto-merge enabled.
