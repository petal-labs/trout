# `trout publish` and self-service registry admission — design (#32)

Part of #18 (Phase 17, v0.3.0). Builds on the protocol in #31 (`docs/registry-v0.3.md`,
`crates/trout-registry`) and changes one part of it (ownership, below).

## Intent

A maintainer can see exactly what will ship (`trout publish --dry-run`), then publish
those tested bytes by pushing a tag. Publishing must be **low friction on both sides**:
no tokens or approvals for publishers, and no routine work for the registry operator.
Security comes from signatures bound to each package's own workflow, a public
transparency log, an index key isolated from package code, immutable versions, and full
re-verification by consumers (#33), not from human gatekeeping.

This issue delivers the real `trout:public` feed in `petal-labs/trout-index` and an
end-to-end public release of a demo package.

## Goals

- Deterministic archives: identical inputs give identical bytes.
- `trout publish --dry-run [--json]` lists files, dependencies, capabilities, trust
  requirements, digests and gate results without publishing.
- Self-service: claim a name with an issue form, publish by pushing a tag.
- Gates (fmt, check, verify, test) run in the publisher's workflow and again,
  independently, at admission, on the exact archive.
- Untrusted package code never runs in a job that holds the index key.
- Index updates are serialized and conditional; versions are immutable; a version is
  listed only after every object it references is in place and verifies.
- Owner-initiated yanks without operator involvement; nothing is deleted, no version reuse.
- A complete publish demonstrated twice: against a local static feed in CI (fixture
  Sigstore), and for real (production Sigstore, GitHub Actions) from
  `petal-labs/trout-hello` into `petal-labs/trout-index`.
- Documentation: publishing guide, name policy and dispute process, yank steps.

## Non-goals

- Registry dependency resolution, lockfile pins, install-time verification, vendoring (#33).
  #32 adds only the manifest syntax for version dependencies and publishes it.
- Bundled Alethe proofs (blocked on #30). Records publish `proof_manifest: null`.
- `trout info` (#34), search catalog and `trout search` (#35).
- Stable custom domain, Release-asset blob routing, second origin and migration (#36).
- The final root key ceremony.

## Anti-goals

- A private root key or the index key printed, committed, sent through an agent, or
  available to a job that runs package code.
- Any path where a release becomes selectable without passing admission.
- A publisher identity that other repositories can also obtain.
- Friction that makes publishing feel like an application process.

## Decisions made with Erik

1. **A dedicated public registry repo now:** `petal-labs/trout-index` (created
   2026-12-22, public). It serves the feed via GitHub Pages and holds the online index key
   in a protected environment. Releases are signed with production Sigstore.
2. **Provisional real root now, rotated before v0.3.0.** Erik generates a 2-of-3 Ed25519
   root locally (expiry about one year). A ceremony root replaces it through #31's
   double-signed rotation before v0.3.0 ships.
3. **Demo package: new minimal repo `petal-labs/trout-hello`.**
4. **Self-service trusted publishing (Option A).** The PyPI "trusted publishers" model:
   names are first come, first served with a takedown process; new packages need no human
   and no root signature; the operator handles only disputes, abuse and root renewal.

Superseded during design: owners in the offline root for every package, PR-based
submission with a publisher token, and human-reviewed yanks. These were judged too much
friction for publishers and the operator.

## Approaches considered

- **Admission location:** (A) workflows in this repo against a local feed; (B, chosen)
  a real registry repo with real keys; (C) publisher-only admission — rejected, the issue
  requires independent enforcement.
- **Root custody:** (A, chosen) provisional root, rotate later; (B) full ceremony now;
  (C) a `trout:staging` registry ID.
- **Demo package:** (A, chosen) `trout-hello`; (B) a Phase 19 package; (C) a package
  inside `petal-labs/trout`.
- **Ownership and submission:** (A, chosen) self-service trusted publishing with polling;
  (B) owners in the root, approved in weekly batches; (C) owners in the root per package
  plus PR submission with tokens — strongest, highest friction.

## Protocol change to #31: ownership moves to index-signed metadata

#31 is merged but not deployed, so v1 changes in place (no format bump).

- `IndexDoc` (per-package version list, signed by the index key) gains
  `owners: [Authorization]`, using the existing `{kind, identity, issuer, not_before,
  not_after}` shape. An index document may list owners and zero versions.
- The root's `owners` map becomes **overrides**: if the root names owners for a package,
  they are authoritative and the index document's owners are ignored. The root uses this
  for transfers, disputes and takedowns. The root keeps `reserved` and `revoked`.
- Client rule: authorize a release against root overrides if present, otherwise against
  the index document's owners. The client remembers the owners it has accepted per package
  (in `ClientState`). An index document whose owners differ from the remembered set, with
  no root override, is rejected (`Tampered`). Appending a `not_after` to close a window is
  allowed; adding or replacing an owner is not.
- Security consequence, stated plainly: if the online index key leaks, an attacker can
  claim unclaimed names, and can change owners for *fresh* clients that have never seen
  the package. Returning clients detect the change, existing lockfiles pin exact record
  and archive digests (#33), and every release stays visible in the public Rekor log with
  its signer identity. Root keys can revoke, override owners and rotate the index key.
- Update `docs/registry-v0.3.md`, the model, client, testkit, example feed and tests.

## Architecture

| Party | Holds | Does |
|---|---|---|
| Package repo | GitHub OIDC in its sign job only | gates, signs the release record, attaches files to its own GitHub Release |
| `trout-index` registration bot | `trout-index` `GITHUB_TOKEN` (contents, issues) | validates issue-form claims, records pending claims |
| `trout-index` intake + admission | nothing secret | polls registered repos, re-verifies signature and authorization, rebuilds, re-runs all gates |
| `trout-index` apply | index key (environment `index`) | serialized: re-verifies, writes the feed, signs documents, deploys Pages |
| Root holders (Erik) | 2-of-3 offline root keys | rare: overrides, revocations, index key rotation, renewal |

### Registration (once per package)

1. Author opens the **Register a package** issue form: name, repository, workflow file
   (default `.github/workflows/publish.yml`).
2. The `register` workflow validates: name syntax (#31 rules), not reserved, not taken,
   not confusable with an existing or pending name, the repository exists and is public.
   On success it commits `registrations/<name>.json` (a *pending* claim) to `main` and
   replies with next steps; on failure it explains and labels the issue for a human.
3. A pending claim becomes ownership only when the first release from that repository's
   workflow is admitted — the Sigstore signature is what proves control of the repo.
   Pending claims expire after 30 days without an admitted release.

Registration commits touch only `registrations/` and are made by the bot itself, so
branch protection can require code-owner review for every other path.

### Publishing (every release)

1. Author pushes tag `v<version>` (must equal the manifest version).
2. Package workflow, job **gate** (no credentials): `trout publish --dry-run --json
   --out dist/`; uploads `dist/` as a workflow artifact.
3. Package workflow, job **sign** (`id-token: write`, `contents: write`, runs no package
   code): recomputes the archive digest and checks it matches the record; signs the record
   bytes with `cosign sign-blob --bundle` (pinned cosign ≥ 3.0.4); verifies the bundle with
   `trout registry verify-release`; creates GitHub Release `v<version>` with
   `<name>-<version>.tar`, `<name>-<version>.record.json`, `<name>-<version>.sigstore.json`.
4. `trout-index` **intake** (schedule every 15 minutes, plus `workflow_dispatch`): lists
   releases of every registered repository with conditional requests; queues versions
   not yet listed or rejected.
5. **admit** (no secrets), one job per candidate, split so package code cannot forge the
   result of the checks that matter:
   - *verify job*: download the three files, `trout registry admit` (Sigstore,
     authorization against root overrides / index owners / pending claim, record–archive
     consistency, version rules, safe unpacking), then `fmt --check`, `check --strict`,
     `verify --strict`, and comparison of derived values (effects, flags, proof counts,
     tree and spec hashes) with the signed record. No package code executes here.
   - *test job*: a fresh runner runs `trout test` on the extracted archive. Package code
     runs only here; it can at most make its own tests pass, which it could do anyway.
6. **apply** (`needs` both admit jobs successful; environment `index`;
   `concurrency: index-apply`, never cancelled): `trout registry apply` re-verifies the
   files and authorization itself (it never trusts admit's outputs beyond pass/fail),
   writes blob and release files, writes the version list with the new version and, for a
   first release, the owner taken from the pending claim, then `registry.json` with
   generation + 1. One commit, fast-forward push only, then Pages deploy.
7. Failure: a bot comment on a tracking issue in `trout-index` mentioning the author,
   with the failed step and log link. Rejections are recorded in `rejections/` so intake
   does not retry identical bytes forever; a new tag or new bytes for an unlisted version
   are retried.

Direct uploads cannot bypass admission: a record that no index lists is not selectable,
and only `apply` holds the index key.

### Yanks (owner self-service)

Authority to yank = write access to the registered repository. GitHub does not let
`trout-index` read an outside repository's permission list without a GitHub App, so the
request lives in the package repo itself:

- `trout publish --yank 0.1.0 --reason "…"` (and `--unyank`) edits `.trout/yanks.toml`
  in the package repo; the author commits and pushes to the default branch.
- Intake reads that file for every registered repo and queues changes; apply signs the
  updated version list. Git history in both repos plus `yank_reason` in the signed list
  are the audit trail. Yanking never deletes files.
- Operator-initiated yanks (abuse, security) go through a reviewed PR to `trout-index`
  adding `yanks/<name>/<version>.json`; serious cases use root revocation.

### Metadata freshness

`registry.json` expires after 7 days, version lists after 30. A daily `refresh` workflow
(same concurrency group, index key, no package code) re-signs any document within half its
lifetime of expiry, with generation + 1.

### Crash and concurrency safety

- `apply` builds the new feed tree in a staging directory and verifies the whole result
  with the #31 client (`RegistryClient` over `DirTransport`: the new version resolves,
  every referenced object fetches and matches) before committing. The git fast-forward
  push is the atomic publish step; Pages deploys only committed trees.
- Conditional write: `apply` refuses if `registry.json`'s generation is not the one it
  read; the fast-forward rule enforces the same remotely.
- Existing `name@version` with the same record digest is a no-op success. Same version,
  different digest is a permanent failure. Files under `blobs/` and `releases/` are
  write-once.

### Publisher identity

Fulcio puts the called workflow in the SAN when a reusable workflow is used, so a shared
signing workflow would give every package the same identity. **The sign job lives in the
package repo's own workflow file.** The owner identity is
`https://github.com/<owner>/<repo>/.github/workflows/publish.yml@refs/tags/v*` with issuer
`https://token.actions.githubusercontent.com`. Gate steps may be shared via a composite
action. `trout publish --init-workflow` writes the template.

### `trout-index` protections

- Branch protection on `main`: code-owner review (Erik) required for everything except
  bot commits to `registrations/` and apply/refresh commits to `feed/`, `rejections/`.
- `apply` and `refresh` refuse to run if workflow files or `toolchain.txt` changed in a
  commit not approved by a code owner (checked against the merge's review state).
- Only the `index` environment holds the key; only `apply.yml` and `refresh.yml` use it.

## `trout publish`

```
trout publish --dry-run [--json] [--out DIR] [--manifest PATH] [-p PKG]
trout publish --init-workflow
trout publish --yank VERSION --reason TEXT | --unyank VERSION
```

Without `--dry-run`, `trout publish` explains that publishing happens by pushing a tag.

### Archive

- Uncompressed POSIX ustar (`<name>-<version>.tar`), written in-tree. Entries sorted by
  path under `<name>-<version>/`; modes 0644/0755; uid/gid 0; empty owner names; mtime 0;
  regular files and directories only.
- Allowlist: rewritten `trout.toml`, every `.tr` file covered by the tree hash, top-level
  `README*`, `LICENSE*`, `NOTICE*`, `CHANGELOG*`. Everything else is excluded by
  construction; the dry run lists skipped top-level entries.
- Limits on entry count and size (builder sets and documents them, consistent with #33);
  refuse symlinks, path escapes and case-folding collisions.

### Manifest rewrite

- New dependency form `name = { version = "^1.2" }` (registry `trout:public` implied);
  `DependencySource::Registry` becomes real for parsing only.
- `workspace = true` / `path` dependencies that also carry `version` are rewritten to the
  registry form; `path`-only or `git` dependencies are rejected as machine-local.
  `allow_effects` grants are kept; `[workspace]` sections are dropped.
- In #32, a package with registry dependencies is refused at the gates with a clear
  "requires registry resolution (#33)" error. `trout-hello` has none.

## `trout registry` (operator tooling)

| Command | Who | Credential |
|---|---|---|
| `keygen --out FILE` | root holders, operator | writes a 0600 private key file, prints the public key |
| `root new` / `root sign` / `root rotate` | root holders | root keys, local only |
| `verify-release` | package sign job, anyone | none |
| `admit` | `trout-index` admit job | none |
| `apply` | `trout-index` apply job | `TROUT_INDEX_KEY` env |
| `refresh` | `trout-index` refresh job | `TROUT_INDEX_KEY` env |
| `register-check NAME` | registration bot | none |

## Toolchain pinning

`trout-index` pins one trout commit and the cvc5 version in `toolchain.txt`. Every job
(package gate and sign, admit, apply, refresh) builds trout from that commit, cached. The
record's `toolchain` is `trout <version>+<commit>`; `verifier_profile` names the cvc5
version, rlimit and verifier policy hash. Admission requires both to equal its pinned
values; mismatched hashes or proof counts are hard failures. After v0.3.0 the pin can
point at a release archive. The package workflow template reads the pin from
`trout-index` so publishers never edit it.

## Sigstore format drift

As of 2026-12, cosign ≥ 3 writes v0.3 bundles and its default signing config lists only
Rekor v1. If that changes to Rekor v2, `verify-release` fails closed in the sign job;
Rekor v2 support would be a separate protocol issue.

## `trout-index` repository layout

```
feed/            # GitHub Pages: root/, registry.json, index/, releases/, blobs/
registrations/   # pending claims written by the registration bot
rejections/      # admission failures (prevents endless retries of identical bytes)
yanks/           # operator yank requests (reviewed PRs)
toolchain.txt
.github/ISSUE_TEMPLATE/register.yml
.github/workflows/  register.yml intake.yml apply.yml refresh.yml pages
CODEOWNERS  PUBLISHING.md  POLICY.md (names, disputes, takedowns)
```

## Root keys (provisional)

Root 1: 3 Ed25519 keys generated by Erik with `trout registry keygen`, threshold 2, expiry
about one year, index key threshold 1, Sigstore trust = production Fulcio chain, Rekor v1
public key and origin, issuer `https://token.actions.githubusercontent.com`, no owner
overrides, reserved names (`std`, `core`, `trout`, plus a short list in `POLICY.md`). The
builder fetches the trust values from Sigstore's TUF repository and records their source.
Root 1 is committed to `trout-index` and to this repo (`registry/trout-public/1.root.json`)
for #33 to embed as the client anchor.

## Testing

- Unit: tar writer golden bytes; allowlist; manifest rewrite; machine-local rejection;
  confusable-name check; yanks file parsing.
- Determinism: publish the same tree twice in different temp dirs with shuffled mtimes and
  permissions ⇒ identical bytes.
- Protocol change: owners from index documents; root override wins; owner change without
  override rejected for returning clients; window closing allowed; regenerated example feed.
- Local end-to-end (fixture Sigstore): register → dry run → sign → admit → apply into a
  directory feed → `RegistryClient` resolves the version and fetches the archive.
- Failure cases: each failing gate; wrong workflow identity or issuer; release from an
  unregistered repo; substituted archive; record disagreeing with derived values;
  conflicting version; identical retry is a no-op; expired pending claim.
- Concurrency: two `apply` runs from one generation ⇒ one wins, the other aborts cleanly;
  failure injected after blobs and before the index ⇒ nothing selectable and the next run
  succeeds; a listed version never changes.
- Real: `trout-hello` v0.1.0 goes through the real pipeline; an opt-in network test here
  resolves it from the published feed.

## Left to the builder

- Archive limits, JSON field names, new error codes (registry range continues after E0518).
- Confusable-name rules (document them in `POLICY.md`).
- Composite action vs. inline steps for the gate job.
- Exact intake bookkeeping (queue, rejection records, rate limits).

## What Erik will need to do

1. Approve `gh repo create petal-labs/trout-hello`.
2. Run `trout registry keygen` three times for root keys and once for the index key; set
   the index key as the `index` environment secret on `trout-index`, then delete the file.
3. Sign root 1 with two of the three root keys.
4. Set branch protection and CODEOWNERS on `trout-index`, and enable GitHub Pages.
