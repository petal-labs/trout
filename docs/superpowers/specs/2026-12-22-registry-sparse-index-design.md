# Signed sparse HTTPS index and portable package identity — design

Issue: #31 (part of #18, milestone v0.3.0). Blocks #32, #33, #34, #35.

## Intent

A Trout client must be able to resolve a public package from ordinary static
files, prove who published each release, and recognize the same release after
the registry moves to different hosting. This issue defines that wire format and
ships the client-side library that verifies it. Later issues build publishing
(#32), installation and `trout.lock` integration (#33), `trout info` (#34) and
`trout search` (#35) on top of it.

The guiding rule from #18: **a signature authenticates bytes; it grants no
effects, FFI privileges or proof status.** Identity and authorization are
decided by a trust root the client already holds, never by where bytes came from.

## Goals

- A versioned protocol document (`docs/registry-v0.3.md`) that specifies every
  file, field, path, signed byte range, verification step and failure mode.
- A static example feed checked into the repo, plus fixture-based
  interoperability tests that resolve a known package from metadata alone,
  without a global catalog and without downloading any archive.
- Portable identity: `registry_id` + canonical package name. No URL, host,
  bucket or redirect target appears in any signed identity or lock input.
- Sigstore verification of immutable release records against authorized
  workflow identities, OIDC issuer, Fulcio trust root and Rekor inclusion proof.
- Separately authenticated mutable metadata (version lists, yanks, routing)
  with generation numbers, expiry and rollback detection.
- Documented ownership transfer, signer rotation, normal yanks vs emergency
  revocations, cold start and offline behavior.

## Non-goals (handled elsewhere)

- `trout publish`, quality gates, GitHub Actions admission (#32).
- MVS over registry deps, archive extraction, writing registry entries into
  `trout.lock`, new `trout.toml` keys, vendoring (#33).
- `trout info` / `trout search` commands and catalog (#34, #35).
- Hosting on Pages/Releases and the S3 migration rehearsal (#36).
- The real `trout:public` root keys, key ceremony and live Sigstore trust
  material (#32 or #36).
- Sigstore bundle formats other than GitHub Actions' current default.
- OCI distribution (#37) and private registries / auth (#38).
- Matching bundled Alethe proofs to local obligations (#30). This issue only
  binds a proof-manifest hash (or explicit absence) and publisher counts into
  the signed record.
- A test against the live public-good Sigstore instance. Real signed releases
  arrive with #32; #31 uses a fixture trust root.

## Anti-goals

- Any code path where a valid signature, a mirror, or a redirect changes what
  a package is allowed to do or who may publish it.
- Storage URLs leaking into release identity or lock inputs (would make the
  #36 migration require re-signing).
- Hand-rolled elliptic-curve or X.509 cryptography.
- Growing `trout-kernel` or giving it dependencies.

## Constraints

- New crate `crates/trout-registry`, `#![forbid(unsafe_code)]`, workspace lints.
  `trout-kernel` stays zero-dependency; SHA-256 reuse from `trout_kernel` is fine.
- Cryptography from RustCrypto (decided by Erik): `p256`, `p384`, `ecdsa`,
  `x509-cert`/`der`/`spki`, and `ed25519-dalek` for Ed25519. Versions must form
  one consistent set so `cargo-deny` `multiple-versions = "deny"` still passes.
- `deny.toml` license allow-list may need `BSD-3-Clause` (dalek crates). Adding
  it is permitted for this crate's deps.
- No async runtime, no TLS stack in-process. HTTPS GET goes through `curl`
  (same precedent as `trout setup cvc5`) behind a `Transport` trait.
- JSON: hand-written strict parser/serializer inside `trout-registry` (the
  project has no serde). The kernel's `JsonVal` is output-only.
- CI: add `trout-registry` to the coverage gate (≥85%), `cargo-deny`, clippy
  and fmt jobs.

## Approaches considered

1. **RustCrypto crates in a new `trout-registry` crate, Sigstore bundle and
   Rekor logic written in-tree.** Audited primitives, small dep tree, keeps the
   kernel clean. **Chosen.**
2. **`sigstore` crate.** Complete, but pulls tokio, reqwest and a TLS stack;
   breaks `cargo-deny` duplicate-version rules and the project's lean-deps norm.
3. **Shell out to `cosign verify-blob`.** No crypto deps, but every registry
   user must install cosign, and verification semantics live outside our tests.

## Design

### Trust model: three roles

| Role | Key type | Signs | Changes how often |
| --- | --- | --- | --- |
| **Root** | Ed25519, threshold *t* of *n* (offline) | `root.json`: index keys, Sigstore trust material, publisher authorizations (owners), emergency revocations | Rarely; versioned chain |
| **Index** | Ed25519, threshold (online, held by protected workflow) | `registry.json` (bootstrap/routing), per-package version lists incl. yanks | Every publish / yank |
| **Publisher** | Sigstore keyless (Fulcio cert + Rekor) | Immutable release records | Per release |

A compromised index key can withhold or reorder lists and yank, but cannot
authorize a new publisher, forge a release record, or un-revoke a release:
those need root or the authorized workflow identity.

The **cold-start anchor** is a `root.json` the client is constructed with.
**Decided (Erik): #31 ships the mechanism only.** Tests and the example feed
use a fixture root. The real public root for `trout:public`, its key ceremony
and the live Sigstore trust material are embedded by a later issue (#32 or
#36); until then no public root is compiled in, and the API requires the
caller to supply one.

### Files and paths (all relative to the registry base URL)

```
registry.json                      bootstrap (index-signed)
registry.json.sig
root/<version>.root.json           root chain (root-signed), 1.root.json …
root/<version>.root.json.sig
index/<prefix>/<name>.json         per-package version list (index-signed)
index/<prefix>/<name>.json.sig
releases/<name>/<version>.json             immutable release record
releases/<name>/<version>.sigstore.json    Sigstore bundle over the record bytes
blobs/sha256/<hh>/<hex>            digest-addressed archives and proof manifests
```

`<prefix>` follows the cargo sparse scheme: `1/`, `2/`, `3/<c0>/`, else
`<c0c1>/<c2c3>/`. Everything is plain HTTPS GET with `If-None-Match` /
`If-Modified-Since`; a `304` reuses the cached, previously verified file (its
expiry is still re-checked).

### Signed bytes

- Every document is canonical JSON: UTF-8, object keys sorted bytewise, no
  insignificant whitespace, integers only (no floats), no duplicate keys,
  strings with minimal escaping, a single trailing `\n`. The client re-serializes
  every parsed document and rejects it if the bytes differ (closes parser
  differentials).
- Every document carries `"type"` (e.g. `"trout.release.v1"`,
  `"trout.index.v1"`, `"trout.registry.v1"`, `"trout.root.v1"`) and
  `"registry_id"`. The type field is the domain separator: a signature over one
  document type can never verify as another, and a document for registry A is
  rejected by a client resolving registry B.
- Ed25519 signatures (`.sig` files) and the Sigstore message signature are over
  **the exact file bytes**. A `.sig` file is canonical JSON
  `{"signatures":[{"keyid":"<hex sha256 of pubkey>","sig":"<base64>"}]}`.

### Forward compatibility

Each document has `"format": <int>` and an optional `"critical": [<field>…]`.
Unknown fields are ignored unless named in `critical`; an unknown critical
field, or a `format` above the client's supported major, is a hard error. This
is the "unknown required fields" rule.

### Package identity and names

- Identity = `(registry_id, name)`. Release identity adds `version` and the
  SHA-256 of the release-record bytes.
- Canonical names: ASCII `[a-z][a-z0-9-]*`, length 1–64, no leading, trailing
  or consecutive `-`. Uppercase, `_`, non-ASCII are rejected, not folded, so
  every name has exactly one spelling and no confusables exist.
- Import mapping: `-` → `_` (`trout-http` → `trout_http`). Since `_` is not
  legal in names, the mapping is injective.
- Reserved names (`std`, `core`, `trout`, plus a list in the root) cannot be
  published except by the owner the root assigns.
- Versions are SemVer (existing `pkg::semver`); a `(name, version)` pair is
  never reused, even after yank or revocation. The version list records every
  version ever accepted; the client rejects a list that drops a previously
  seen version or changes its `record_sha256`. Only `yanked`/`yank_reason` may
  change, in either direction, by the index key. *(Builder call.)* Because an
  index key can un-yank, security withdrawals must use root revocation, never
  a yank; the protocol doc says so.
- Curated registry: every publishable name needs an `owners` entry in the
  root. There is no default or index-delegated publishing for unowned names.
  `reserved` only blocks names (`std`, `core`, …) that must never be owned.

### Document contents

**`root.json`** (`trout.root.v1`): `version`, `expires`, root keys + threshold,
index keys + threshold, Sigstore trust material (Fulcio CA certs in DER/base64,
Rekor log public keys with log IDs, accepted OIDC issuers), `owners`:
map name → list of authorizations `{identity, not_before, not_after?}` where
`identity` is a Fulcio SAN URI pattern (exact repo + workflow path, tag-ref
pattern). **Decided (Erik): ownership changes keep old releases valid.** A
release verifies if its logged signing time falls inside the window of an
authorization whose identity matches. A transfer or workflow rotation closes
the old window (`not_after`) and opens a new one; bad old releases are killed
by revocation, not by transfer. `reserved` names,
`revoked`: list of `{name, version, record_sha256, reason}`.
Rotation: version N+1 must be signed by a threshold of N's root keys **and**
N+1's own root keys (TUF-style). The client walks the chain from its stored
version and never goes backwards.

**`registry.json`** (`trout.registry.v1`): `generation`, `expires`, protocol
version, `root_version` it expects, optional `blob_routes`: an authenticated,
replaceable map from blob digest prefix (or `*`) to an absolute base URL. Default
is relative `blobs/`. Changing routes never touches release records.

**Version list** (`trout.index.v1`): `name`, `generation`, `expires`,
`versions`: `[{version, record_sha256, yanked: bool, yank_reason?}]`.

**Release record** (`trout.release.v1`): `name`, `version`, `dependencies`
`[{registry_id, name, req}]` (cross-registry deps are representable but only
`trout:public` is valid in v0.3), `archive {sha256, size}`, `source_tree_hash`,
`spec_closure_hash`, `proof_manifest`: `{sha256, size}` or `null` (explicit
absence), `toolchain`, `verifier_profile`, `effects` [declared ambient effects],
`ffi` [library names], `unverified` [module paths], `proof_counts`
`{obligations, proved, trusted_exemptions}` (proved and exemptions are distinct
fields; exemptions never count as proved).

### Release verification (Sigstore)

Given record bytes `R` and bundle `B`:
1. Parse `B` (Sigstore bundle JSON, `messageSignature` variant). The digest in
   `B` must equal SHA-256(`R`).
2. Leaf cert chains to a Fulcio CA in the root (ECDSA P-256/P-384, validity
   checked at the Rekor integrated time, not wall clock).
3. Leaf SAN URI matches an `owners[name]` authorization whose
   `[not_before, not_after)` window contains the authenticated signing time; OIDC issuer extension
   (`1.3.6.1.4.1.57264.1.8`, legacy `.1.1`) is an accepted issuer.
4. Signature over `R` verifies with the leaf key.
5. Rekor: the tlog entry body matches (hash, signature, cert), RFC 6962
   inclusion proof recomputes the root, and the checkpoint is signed by a
   Rekor key in the root. Missing inclusion evidence fails.
6. The record's `(registry_id, name, version)` and SHA-256 match what the
   version list advertised, and the release is not in `root.revoked`.

**Decided (Erik): support exactly the format GitHub Actions signing produces
by default today.** At plan time the builder checks the current default
(bundle version, Rekor v1 vs v2, signing-time source) and implements that one
path completely, including authenticating the signing time: the signed entry
timestamp for Rekor v1, or the RFC 3161 timestamp for Rekor v2 (with TSA
certs added to the root). Other formats are out of scope for #31.

### Freshness, rollback and offline

- Client state in `~/.trout/registry/<registry_id>/state.json`: last root
  version, last `registry.json` generation, per-package last generation and the
  set of `(version, record_sha256)` seen.
- Reject: lower generation than stored, expired documents (clock injectable for
  tests), a version list that drops or changes a seen version, root rollback.
- Cold start: trust the compiled-in root, then walk the chain. Freeze/replay of
  an older unexpired list is possible only within its expiry window; documented.
- Offline: release records and bundles are immutable and verify offline, so a
  locked build needs no fresh metadata. Version-list freshness is not required
  offline; revocation is checked against the newest cached root and the result
  reports how stale it is.
- Yank vs revocation: a **yank** (index key, version list) hides the version
  from new resolution but locked builds keep working. A **revocation** (root
  key, `root.revoked`) fails verification everywhere, including locked and
  offline builds once the root is seen.

### Library surface (for #32–#35)

- Transports are an ordered list of origins. Every file is fetched from the
  first origin that serves it and falls back to the next on failure. Mixing
  origins within one resolution is allowed because each file is verified on
  its own (signature, generation, digest). Cache validators (ETag,
  Last-Modified) are stored per origin. The two-origin test covers both "each
  origin alone gives identical identities and lock inputs" and "failover
  mid-resolution". *(Builder call.)*
- `Transport` trait: `get(path, cache_validators) -> Fetched | NotModified`.
  Implementations: `CurlTransport` (https only, `--proto =https`, size limits)
  and `DirTransport` (local directory, for tests and file mirrors).
- `RegistryClient::new(trust_root, transports, state_dir, clock)`;
  `resolve(name) -> VerifiedVersionList`;
  `release(name, version) -> VerifiedRelease` (record + bundle verified, no
  archive fetch); `blob_url(digest)`.
- `RegistryLockInput { registry_id, name, version, record_sha256,
  archive_sha256 }`: the only values #33 may write to `trout.lock`.
- Errors as a typed enum with stable diagnostic codes in an unused range (`E0412` is already taken; builder picks a free block).

### Example feed and fixtures

- Checked-in feed under `crates/trout-registry/tests/fixtures/feed/` (linked
  from the protocol doc) with a fixture root, a fixture Fulcio CA and Rekor key,
  and at least two packages including `trout-http` with a dependency.
- A dev-only generator (`examples/gen_fixtures.rs`) rebuilds the feed
  deterministically from fixed seeds (RFC 6979 ECDSA, fixed Ed25519 keys), so
  fixtures are reproducible and reviewable.
- Tests required by the acceptance criteria: resolve from metadata alone; two
  origins (two `DirTransport`s) yield identical identities and lock inputs;
  substitution of registry, package, version, archive hash or signer rejected;
  name normalization collisions; missing required field; unknown critical
  field; wrong workflow identity; wrong issuer; missing inclusion proof; bad
  checkpoint signature; expired metadata; replayed older generation; yanked
  release (hidden from resolution, still verifiable by exact lock input);
  revoked release (always rejected); root rotation good and bad.

## What's left to the builder

- Exact RustCrypto versions and feature set that pass `cargo-deny`.
- Exact `registry_id` string and diagnostic code assignments.
- Internal module layout of `trout-registry`.
- Size limits for fetched documents, and `curl` flags.
- Whether the protocol doc also gets an mdBook page (the book is CI-built).

## Implementation notes

- Sigstore target confirmed at plan time: the public-good default is still a v0.3 bundle
  on Rekor v1, so v1 verifies the inclusion proof, the signed checkpoint and the SET (for
  the integrated time). TSA and Rekor v2 are out of scope.
- The leaf identity may be one URI (workflow) or one email SAN. Owner patterns still decide
  authorization, and a workflow pattern never matches an email. This lets a real Sigstore
  staging bundle exercise every verification step in tests.
- Diagnostics use `E0500`–`E0518`.
- Origin failover: a file is absent only if at least one origin answered "not found";
  if every origin failed, the transport error is reported.
