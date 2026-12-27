# Signed Sparse HTTPS Registry and Portable Package Identity

This document captures the architectural decisions behind Trout's static, cryptographically verified package registry protocol (specified in detail in [docs/registry-v0.3.md](../registry-v0.3.md) and implemented in `crates/trout-registry`).

## Intent

A Trout client must be able to resolve a public package from ordinary static files, verify who published each release, and recognize the same release after the registry moves to different hosting.

The guiding security rule is: **a signature authenticates bytes; it grants no effects, FFI privileges, or proof status.** Identity and authorization are decided by a trust root the client already holds, never by where bytes were fetched from.

## Design Goals

- **Static, mirrorable wire format:** Every registry file is served over plain HTTPS GET with standard HTTP caching (`If-None-Match` / `If-Modified-Since`). Resolving a package requires no global catalog and no archive download.
- **Portable package identity:** Identity is `(registry_id, name)`. Release identity adds `version` and the SHA-256 of the release-record bytes. No URL, host, bucket, or redirect target ever appears in a signed identity or lock input.
- **Keyless publisher authenticity:** Immutable release records are verified via Sigstore bundles against authorized workflow identities, accepted OIDC issuers, a Fulcio trust root, and a Rekor transparency-log inclusion proof.
- **Separately authenticated mutable metadata:** Version lists, yanks, and blob routing carry generation numbers, expiry timestamps, and rollback detection.
- **Explicit lifecycle semantics:** Clear separation between ownership transfer, signer rotation, normal yanks, emergency revocations, cold start, and offline verification.

## Security Non-Goals and Invariants

- No code path may let a valid signature, mirror, or redirect change what capabilities a package is allowed to exercise.
- Storage URLs must never leak into release identity or lock inputs so hosting migrations never require re-signing releases.
- No hand-rolled elliptic-curve or X.509 cryptography.
- `trout-kernel` remains strictly zero-dependency and `unsafe`-free; registry verification lives in `crates/trout-registry` (`#![forbid(unsafe_code)]`), reusing `trout-core`'s SHA-256 (backed by the RustCrypto `sha2` crate).

## Architecture Decisions & Tradeoffs

### Cryptographic Dependencies and Transport

Three approaches were evaluated for Sigstore and Rekor verification:

1. **RustCrypto primitives in `trout-registry` with in-tree Sigstore/Rekor verification (chosen):** Uses audited primitives (`p256`, `p384`, `ecdsa`, `x509-cert`/`der`/`spki`, `ed25519-dalek`) with a minimal dependency graph that satisfies `cargo-deny`'s `multiple-versions = "deny"` rule, while keeping `trout-kernel` untouched.
2. **Pulling an external `sigstore` crate (rejected):** Pulls an async runtime (`tokio`), HTTP client (`reqwest`), and full TLS stack into the compiler/CLI dependency tree, conflicting with the workspace's lean dependency policy.
3. **Shelling out to `cosign verify-blob` (rejected):** Forces every consumer to install `cosign` and moves verification semantics outside the compiler's own test suite.

For network fetches, the registry client uses a `Transport` abstraction with `CurlTransport` (HTTPS-only with size limits, avoiding an in-process async HTTP/TLS stack in the CLI) and `DirTransport` (local directory feeds for tests, vendoring, and file mirrors). JSON parsing and canonical serialization are hand-written and strict so the workspace stays free of `serde`.

### Trust Model: Three Roles

| Role | Key type | Signs | Rotation / Change Frequency |
| --- | --- | --- | --- |
| **Root** | Ed25519, threshold *t*-of-*n* (offline) | `root.json`: index keys, Sigstore trust material, owner overrides, reserved names, emergency revocations | Rarely; double-signed versioned chain |
| **Index** | Ed25519, threshold (online, isolated in a protected environment) | `registry.json` (bootstrap/routing), per-package version lists (including owners and yanks) | Every publish, yank, or freshness refresh |
| **Publisher** | Sigstore keyless (Fulcio cert + Rekor) | Immutable release records | Per release |

A compromised index key can withhold or reorder version lists and toggle yanks, but cannot forge a release record for an existing package, override root-pinned ownership, or un-revoke a release.

> **Ownership placement:** The initial design placed per-package `owners` in offline `root.json`; to support low-friction self-service publishing, day-to-day package ownership was moved into index-signed version lists while `root.json`'s `owners` map acts as authoritative overrides for transfers, disputes, and takedowns. See [registry-publishing.md](registry-publishing.md) for the full ownership model and security tradeoffs.

### Ownership Transfer and Historical Releases

**Decision:** Ownership changes preserve the validity of previously published releases.

Each owner authorization carries a `[not_before, not_after)` validity window. A release verifies if its authenticated Rekor signing time falls within a matching authorization's window. Transferring ownership or rotating a publishing workflow closes the old window (`not_after`) and opens a new one. Malicious historical releases are invalidated explicitly via root revocation rather than by breaking old locks during legitimate transfers.

### Feed Layout and Multi-Origin Failover

All paths are relative to the registry base URL:

```text
registry.json                              bootstrap and blob routing (index-signed)
registry.json.sig
root/<version>.root.json                   root chain (root-signed), 1.root.json ...
root/<version>.root.json.sig
index/<prefix>/<name>.json                 per-package version list (index-signed)
index/<prefix>/<name>.json.sig
releases/<name>/<version>.json             immutable release record
releases/<name>/<version>.sigstore.json    Sigstore bundle over exact record bytes
blobs/sha256/<hh>/<hex>                    digest-addressed archives and proof manifests
```

`<prefix>` follows the sparse index convention: `1/`, `2/`, `3/<c0>/`, otherwise `<c0c1>/<c2c3>/`.

Transports form an ordered list of origins. Each file is fetched from the first origin that succeeds and falls back on error. Mixing origins within a single resolution is safe because every object is independently authenticated by signature, generation, or content digest. HTTP cache validators (`ETag`, `Last-Modified`) are tracked per origin; a file is treated as absent only if at least one origin explicitly reports not found.

### Canonical Signed Bytes and Forward Compatibility

- **Canonical JSON:** Every signed document uses canonical UTF-8 JSON (bytewise-sorted object keys, no insignificant whitespace, integers only, no duplicate keys, minimal string escaping, single trailing `\n`). Clients re-serialize parsed documents and reject any byte mismatch to eliminate parser-differential attacks.
- **Domain separation:** Every document carries `"type"` (`trout.root.v1`, `trout.registry.v1`, `trout.index.v1`, `trout.release.v1`) and `"registry_id"`. A signature over one document type or registry can never validate as another.
- **Exact-byte signatures:** Both `.sig` files (canonical JSON lists of `{keyid, sig}`) and Sigstore message signatures cover the exact file bytes.
- **Forward compatibility:** Documents carry `"format": <int>` and optional `"critical": [<field>...]`. Unknown fields are ignored unless listed in `critical`; an unknown critical field or unsupported major format version is a hard error.

### Package Naming and Version Immutability

- **Canonical names:** Strictly ASCII `[a-z][a-z0-9-]*`, length 1–64, with no leading, trailing, or consecutive `-`. Uppercase letters, `_`, and non-ASCII characters are rejected rather than folded so every name has one canonical spelling.
- **Import mapping:** `-` maps to `_` (`trout-http` → `trout_http`). Because `_` is disallowed in package names, the mapping is injective.
- **Immutable versions:** Versions follow SemVer and a `(name, version)` pair is never reused, even after a yank or revocation. Version lists are append-only with respect to `(version, record_sha256)`; clients reject any list that drops a previously seen version or alters its `record_sha256`.
- **Yank vs. revocation:**
  - A **yank** (index key, mutable in either direction in the version list) hides a version from new resolution while allowing existing locked builds to continue working.
  - Because an index key can un-yank, security withdrawals must use **root revocation** (`root.revoked`), which causes verification to fail everywhere—including locked and offline builds once the updated root is observed.

### Release Verification (Sigstore)

The registry targets Sigstore v0.3 bundles with Rekor v1 transparency-log proofs (the default produced by GitHub Actions keyless signing). Given record bytes `R` and bundle `B`:

1. Parse `B` (`messageSignature` variant) and verify its digest matches `SHA-256(R)`.
2. Verify the leaf certificate chains to a Fulcio CA in `root.json` (ECDSA P-256/P-384), with certificate validity checked at the authenticated Rekor integrated time rather than wall clock.
3. Verify the leaf SAN matches an authorized owner whose `[not_before, not_after)` window contains the authenticated signing time, and that the OIDC issuer extension (`1.3.6.1.4.1.57264.1.8`, legacy `.1.1`) is accepted by the root. (Workflow owner patterns never match email SANs.)
4. Verify the signature over `R` using the leaf public key.
5. Verify the Rekor v1 entry body (hash, signature, cert), RFC 6962 inclusion proof, root-signed checkpoint, and signed entry timestamp (SET). Missing inclusion evidence fails closed.
6. Verify the record's `(registry_id, name, version)` and SHA-256 match the version list entry and that the release is not listed in `root.revoked`.

### Freshness, Rollback Protection, and Offline Semantics

- **Root chain rotation:** Root version `N + 1` must be signed by a threshold of both version `N`'s root keys and version `N + 1`'s root keys (TUF-style). Clients walk forward from their anchor and never roll back.
- **State tracking:** Clients persist last-seen root version, `registry.json` generation, per-package index generation, accepted owners, and seen `(version, record_sha256)` pairs. Lower generations, expired metadata, dropped/altered versions, or root rollbacks are rejected (`E0500`–`E0518`).
- **Offline verification:** Release records and Sigstore bundles are immutable and verify offline without fresh mutable metadata. Offline builds enforce revocations against the newest locally cached or vendored root and report that root's freshness.
- **Lock inputs:** Only `(registry_id, name, version, record_sha256, archive_sha256)` flow into `trout.lock`, ensuring two distinct mirrors produce byte-identical identities and locks.
