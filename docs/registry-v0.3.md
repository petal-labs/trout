# Trout Registry Protocol v1 (Trout v0.3)

This document specifies the static, signed, sparse HTTPS registry that Trout clients read
packages from. Anyone can host or mirror the files; only the registry root decides who may
publish each package name. The reference implementation is
[`crates/trout-registry`](../crates/trout-registry). A complete example feed lives in
[`crates/trout-registry/tests/fixtures/feed`](../crates/trout-registry/tests/fixtures/feed).

The protocol does not depend on OCI or private authentication.

> A signature authenticates bytes. It grants no effects, FFI privileges or proof status.
> Capability grants and `[trust]` approvals stay in the consuming project's root manifest.

## 1. Identity

| Concept | Definition |
| --- | --- |
| Registry ID | A logical `<namespace>:<name>` string, for example `trout:public`. Never a URL. |
| Package identity | Registry ID plus canonical package name. |
| Release identity | Package identity, version, and the SHA-256 of the release record bytes. |
| Lock input | `registry_id`, `name`, `version`, `record_sha256`, `archive_sha256`. No URLs. |

Moving the registry to new hosting changes none of these values, so lockfiles stay
byte-identical and releases never need to be re-signed.

### Package names

A canonical name matches `[a-z][a-z0-9-]*`, is 1–64 bytes long, and contains no trailing
`-` and no `--`. Uppercase letters, `_`, `.` and non-ASCII characters are **rejected, not
folded**, so every package has exactly one spelling and no two names can collide after
normalization.

The Trout import identifier replaces `-` with `_` (`trout-http` → `trout_http`). Because `_`
cannot appear in a name, the mapping is one-to-one.

`std`, `core` and `trout` can never be published. The root can reserve more names.

**Registration and confusable names.** A name is claimed by a registration
(`registrations/<name>.json` in the index repository: canonical JSON with `type`
`trout.registration.v1`, `format` 1, `name`, `repository` (`<owner>/<repo>`), `workflow`
and `registered_at`; unknown fields are rejected). A claim is refused if the name is
invalid, reserved, taken (it has a version list or a root owner override), already
claimed, or *confusable* with a listed, claimed, overridden or reserved name. Two names
are confusable when their skeletons are equal. The skeleton is built in this order:
lowercase the name, drop every `-`, map `0`→`o`, `1`→`l`, `i`→`l` and `5`→`s`, then
replace each `rn` with `m`, left to right. So `tr0ut-json` and `troutjson` collide with
`trout-json`, while `trout-jsom` does not. A claim stays pending until the first release
signed by `https://github.com/<repository>/<workflow>@refs/tags/v*` (issuer
`https://token.actions.githubusercontent.com`, not before `registered_at`) is admitted.
A pending claim expires 30 days after `registered_at` and authorizes only a first release:
once a version list exists, its owners (or a root override) govern. The repository is
compared with the certificate identity exactly, including case. Admission also requires a
fresh root, and a GitHub workflow certificate issued for a tag must name
`refs/tags/v<version>` of the record it signs.

### Versions

Versions are canonical SemVer (`MAJOR.MINOR.PATCH`, optional pre-release, no build
metadata, no `v` prefix). A `(name, version)` pair is never reused, even after a yank or a
revocation.

## 2. Files

All paths are relative to the registry base URL and are fetched with a plain HTTPS `GET`.
Clients send `If-None-Match` and `If-Modified-Since` when they hold a verified copy; a
`304 Not Modified` reuses that copy, which is re-verified (including expiry) before use.

```text
registry.json                           bootstrap and routing        (index-signed)
registry.json.sig
root/<N>.root.json                      root chain, N = 1, 2, ...    (root-signed)
root/<N>.root.json.sig
index/<prefix>/<name>.json              version list                 (index-signed)
index/<prefix>/<name>.json.sig
releases/<name>/<version>.json          immutable release record
releases/<name>/<version>.sigstore.json Sigstore bundle over the record bytes
blobs/sha256/<hh>/<hex>                 archives and proof manifests, by digest
```

`<prefix>` follows the cargo sparse layout: `1` for one-letter names, `2` for two letters,
`3/<c0>` for three, and `<c0c1>/<c2c3>` otherwise. For example `trout-http` lives at
`index/tr/ou/trout-http.json`. `<hh>` is the first two hex digits of the digest.

Path segments contain only ASCII letters, digits, `.`, `-` and `_`; `.` and `..` segments
are refused.

## 3. Canonical documents and signed bytes

Every JSON document is canonical:

- UTF-8; object keys sorted bytewise; no insignificant whitespace;
- integers only (no fractions or exponents), within the signed and unsigned 64-bit range;
- no duplicate keys; strings escape only `"`, `\` and control characters
  (`\b \f \n \r \t`, otherwise `\u00xx` with lowercase hex);
- exactly one trailing `\n`.

Clients parse the document, re-serialize it, and reject it unless the bytes are identical.
Signatures always cover **the exact file bytes**.

Every signed document carries:

| Field | Meaning |
| --- | --- |
| `type` | Document type, the signature domain separator (`trout.root.v1`, `trout.registry.v1`, `trout.index.v1`, `trout.release.v1`). |
| `format` | Integer format version. This client supports `1`. A higher value is an error. |
| `registry_id` | The registry the document belongs to. A mismatch is a substitution error. |
| `critical` | Optional list of field names the reader must understand. |

**Compatibility rule.** Unknown fields are ignored unless they are named in `critical`. A
client that meets an unknown critical field, a higher `format`, or a higher `protocol`
refuses the document and asks the user to upgrade.

### Ed25519 signature files

A `.sig` file is canonical JSON:

```json
{"signatures":[{"keyid":"<hex SHA-256 of the raw 32-byte key>","sig":"<base64>"}]}
```

A document verifies when at least `threshold` **distinct** keys from the relevant key set
have a valid strict Ed25519 signature over the document bytes.

Timestamps are `YYYY-MM-DDTHH:MM:SSZ` (UTC). Binary values are padded standard base64.
Digests are lowercase hex SHA-256.

## 4. Roles

| Role | Keys | Signs | Compromise impact |
| --- | --- | --- | --- |
| Root | Ed25519, threshold *t* of *n*, kept offline | `root/<N>.root.json` | Full control; recovered out of band. |
| Index | Ed25519, threshold, held by the protected publishing workflow | `registry.json`, version lists (with owners), yanks | Can withhold, delay or yank, and can claim unclaimed names (§8), but cannot override root owners, change owners a client has already accepted, forge a release or undo a revocation. It may close an owner's window only after the latest signing time of any release of the package a client has accepted; it cannot backdate a closure. |
| Publisher | Sigstore keyless (Fulcio certificate + Rekor) | Release records | Limited to the names and time windows its owner authorizations grant. |

## 5. Documents

### 5.1 Root (`trout.root.v1`)

| Field | Type | Meaning |
| --- | --- | --- |
| `version` | int ≥ 1 | Position in the root chain. |
| `expires` | time | After this, online clients refuse the root. |
| `root_keys`, `index_keys` | `{threshold, keys: [base64 Ed25519]}` | Key sets. |
| `sigstore.fulcio_certs` | [base64 DER] | Fulcio CA certificates (roots and intermediates). |
| `sigstore.rekor_logs` | [`{origin, public_key}`] | Trusted Rekor logs: checkpoint origin line and PKIX DER key. |
| `sigstore.oidc_issuers` | [string] | Accepted OIDC issuers. |
| `owners` | `{name: [authorization]}` | Owner overrides (§8). When the root names a package, its list is authoritative (an empty list authorizes nobody) and the version list's `owners` are ignored. Usually empty. |
| `reserved` | [name] | Names that may never be published. |
| `revoked` | [`{name, version, record_sha256, reason}`] | Emergency revocations. |

**Rotation.** Root `N+1` must be signed by a threshold of root `N`'s root keys **and** a
threshold of its own root keys, must name the same registry, and must keep every owner
override of root `N` (§8). Clients walk
`root/<N+1>.root.json` forward until it is not found, never skip a version and never go
backwards.

**Authorizations.** An authorization is `{kind, identity, issuer, not_before, not_after}`:
`kind` is `uri` or `email`, and `not_after` may be `null`. Owners appear in version lists
(§5.3) and, as overrides, in the root.

**Owner identities.** For `kind: "uri"`, `identity` is a Fulcio subject-alternative-name
pattern. A single `*` is allowed only after the last `@`, so the repository and workflow
path always match exactly:

```text
https://github.com/petal-labs/trout-http/.github/workflows/publish.yml@refs/tags/v*
```

For `kind: "email"`, `identity` is an exact email address and wildcards are refused.

A release is authorized when one effective authorization for its package (the root's
override if present, otherwise the version list's `owners`) matches all of: the
certificate identity's kind, the identity, the certificate's OIDC `issuer` (exactly), and
an authenticated signing time inside `[not_before, not_after)`. Binding the issuer per
entry means an identity certified by any other trusted issuer is not authorized.

### 5.2 Bootstrap (`trout.registry.v1`)

| Field | Meaning |
| --- | --- |
| `generation` | Monotonic counter. |
| `expires` | Expiry of this bootstrap. |
| `protocol` | Protocol version; this document describes `1`. |
| `root_version` | Root version the registry expects. A client that cannot verify that root fails. |
| `blob_routes` | `{prefix: "https://.../"}`: an index-signed, replaceable download map. `prefix` is a lowercase hex digest prefix or `*`; the longest match wins. A blob is fetched from `<base>sha256/<hh>/<hex>`. Without a match, blobs come from the relative `blobs/` path. |

Routes affect where bytes are downloaded, never what they are: every blob is checked
against the digest and size in its signed release record.

### 5.3 Version list (`trout.index.v1`)

| Field | Meaning |
| --- | --- |
| `name` | Canonical package name; must match the path it was served from. |
| `generation`, `expires` | As for the bootstrap. |
| `owners` | `[authorization]` (§5.1): the package's publisher authorizations. Required; may be empty only when `versions` is empty. A list with owners and no versions is a claim: the protocol allows such index-side claims, but the `trout-index` flow does not use them (it keeps pending claims in `registrations/` and writes the version list, with its owners, on the first admitted release). |
| `versions` | `[{version, record_sha256, yanked, yank_reason}]`, every version ever accepted. |

Only `yanked` and `yank_reason` may change between generations. Dropping a previously seen
version or changing its `record_sha256` is rejected. Owners may change only as §8 allows.

### 5.4 Release record (`trout.release.v1`)

| Field | Meaning |
| --- | --- |
| `name`, `version` | Release coordinates. |
| `dependencies` | `[{registry_id, name, req}]`. Only same-registry dependencies are valid in v0.3. |
| `archive` | `{sha256, size}` of the source archive blob. |
| `source_tree_hash` | `sha256:<hex>` Merkle hash of the source tree, as in `trout.lock`. |
| `spec_closure_hash` | `sha256:<hex>` transitive spec closure, as in `trout.lock`. |
| `proof_manifest` | `{sha256, size}` of bundled proof certificates, or `null` for explicit absence. |
| `toolchain`, `verifier_profile` | Toolchain and verifier profile that produced the release. |
| `effects` | Sorted ambient effects the package declares (`Async`, `FFI`, `Net`, ...): the union over its own functions, methods and `trusted extern` functions, excluding `@test` and `@sim_test` functions and dependencies. Only ambient effects are listed: `Alloc(pool)` and effect variables (`! E`) are left out. |
| `ffi` | Sorted FFI surface of the package's own code: `[ffi.<name>]` table names plus `trusted extern` function symbols; requires the `FFI` effect. |
| `unverified` | Sorted names of the package's own `@unverified` functions: top-level functions by bare name, methods as `Type::method`, and members of an impl of a spec for a type as `Type::Spec::method`. Dependencies are not included. |
| `proof_counts` | `{obligations, proved, trusted_exemptions}`. `trusted_exemptions` counts `@unverified` functions and `trusted extern` functions, whose contracts are assumed; each is also counted in `obligations` and never as proved, so `proved + trusted_exemptions ≤ obligations`. |

Publisher proof counts are statements, not proof: consumers check bundled certificates
locally and run `trout-verify` for anything uncovered (see #30).

### Proof bundles (format v2)

A package may ship Tier 1 (cvc5) certificates in `proofs/`, one file per verification
condition, named `proofs/<vc_key>.alethe`. A file starts with these two header lines:

```
; trout-proof-bundle-v2
; vc_sha256: <vc_key>
```

`vc_sha256` must equal the file name without `.alethe`. The `; package:` and `; symbol:`
lines that follow are informative and are never trusted.

`vc_key` is the lowercase hex SHA-256 of these fields, each followed by a NUL byte:
the tag `trout-tier1-vc-v1`, the kernel version, the target arithmetic profile, the
verifier policy's canonical string, the canonical `set-logic` command (empty if there is
none), each canonical declaration, and each canonical `(assert f)`, in source order.
Comments are dropped. A certificate therefore serves exactly one obligation under one
policy, and any change to the obligation or the policy changes its key.

A bundle file is used only if it is a regular file (a symlink is not followed) of at most
16 MiB. Trout rechecks every certificate it uses with `trout-kernel`:

- The kernel checks the certificate against a signature taken from the obligation's
  declarations. Clause literals must be Bool, `=` takes operands of one sort, arithmetic
  takes Int or Real, undeclared symbols are rejected, and a declared name may not look
  like a numeral.
- Assumptions made inside an `anchor`/`subproof` are scoped to it. `:discharge` must name
  exactly the anchor's own assumptions, and an id cannot be redefined while an anchor is
  open.
- Every top-level `assume` must equal a formula the obligation asserts, and a certificate
  that uses none of the obligation's assertions is rejected.

A version 1 file (`; trout-proof-bundle-v1`) is ignored with `warning[V0105]`. A file that
is rejected, unreadable or in conflict with another file gives `error[V0106]`, and that
obligation is verified locally instead. The terminal shows the file path and a fixed summary for each
code; the detailed reason, which can quote the dependency's certificate, appears only in
`trout verify --json` under `bundle_diagnostics`.

A package's proofs serve only that package's own obligations. The full verification always
runs: a bundle never makes Trout skip a function. A symbol with any bundle-proven
obligation is never written to the disk cache, and the cache key covers bundle contents.

`trout verify --emit-proofs DIR` runs cold and writes only the root package's own
certificates that cvc5 produced and the kernel checked locally. With nothing to export it
prints `note: no Tier 1 certificates to export` and writes no files.

Today Tier 1 escalation rarely or never proves real Trout functions, because the VC it
sends to cvc5 is a real-arithmetic relaxation. Bundles are usually empty.

## 6. Release signatures (Sigstore)

Release records are signed with Sigstore keyless signing. The client supports the
public-good default: a bundle with media type
`application/vnd.dev.sigstore.bundle.v0.3+json`, a leaf `certificate`, a `messageSignature`,
and a Rekor v1 `hashedrekord` 0.0.1 entry. To verify record bytes `R` with bundle `B`:

1. `B.messageSignature.messageDigest` is `SHA2_256` and equals SHA-256(`R`).
2. Select a log entry whose `logId.keyId` (SHA-256 of the log's PKIX key) belongs to a
   trusted Rekor log.
3. The signed entry timestamp verifies with the log key over the canonical JSON
   `{"body":…,"integratedTime":…,"logID":"<hex>","logIndex":…}`. It authenticates
   `integratedTime`, which is the signing time used everywhere below. A missing SET fails.
4. The RFC 6962 inclusion proof recomputes `rootHash` from SHA-256(`0x00` ‖ body). A
   missing proof fails.
5. The checkpoint is a signed note whose first line equals the log's origin, whose size and
   root equal the proof's, and which carries a signature line
   `— <name> <base64(keyhint ‖ ECDSA signature)>` where `keyhint` is the first four bytes
   of the log ID.
6. The entry body is a `hashedrekord` for SHA-256(`R`), the bundle's signature and the
   bundle's certificate.
7. The leaf certificate chains to a self-signed Fulcio CA in the root, with every
   certificate valid at the signing time; CA certificates must be marked as CAs.
8. The leaf has the code-signing extended key usage, exactly one URI or email identity, and
   an OIDC issuer (extension `1.3.6.1.4.1.57264.1.8`, or legacy `.1.1`) listed in the root.
9. The signature over `R` verifies with the leaf key.
10. The identity, its kind and its issuer are authorized for the package at the signing
    time (§5.1), the release is not revoked, and the record's `registry_id`, `name`,
    `version` and SHA-256 match what the version list or lockfile named.

Rekor v2 entries and timestamp-authority signing times are not accepted by protocol v1.

## 7. Freshness, rollback and offline use

Each client keeps, per registry, the highest verified root version, the last accepted
`registry.json` generation and digest, and for each package the last accepted generation,
digest, the full map of seen versions to record digests, the owners it last accepted,
whether it has seen a root override for the package, and the latest signing time of any
release of the package it has verified.
A client rejects:

- a lower generation than it has seen, or the same generation with different bytes;
- an expired root, bootstrap or version list (online);
- a root rollback, skip, or a cached newer root that cannot be re-verified;
- a version list that drops a seen version or changes its record digest;
- a version list whose owners differ from the accepted owners without a root override (§8);
- a `registry.json` naming a newer `root_version` than the client could verify.

Online clients refresh `registry.json` before every resolution and every locked-build
check. A missing root file is never trusted on its own: because the signed, expiring
bootstrap names the root version the registry expects, an origin that withholds a newer
(for example, revoking) root makes verification fail instead of silently succeeding.

**Cold start.** A new client trusts only the root it was built or configured with, then
walks the chain forward. Before it has seen newer metadata, an attacker can replay an older
document only while that document is unexpired.

**Offline.** Release records and bundles are immutable and verify offline, so a locked build
needs no fresh metadata. Offline clients use only their verified local copies, skip expiry
checks on mutable metadata, still enforce signatures, rollback rules and revocations from
the newest cached root, and report when that root has expired.

## 8. Yanks, revocations and ownership

| | Yank | Revocation |
| --- | --- | --- |
| Signed by | Index key (version list) | Root keys (`revoked`) |
| New resolution | Version not selectable | Version not selectable |
| Locked and offline builds | Keep working | Fail once the client has seen the revoking root |
| Reversible | Yes, by the index key | Only by a new root |

Because the index key can un-yank, **security withdrawals must use revocation, never a
yank.**

**Ownership claims.** A package's owners are the `owners` of its version list, signed by
the index key. The index records the first owners when a name is claimed; a list may name
owners and no versions. Such index-side claims are allowed by the protocol and clients
accept them, but the `trout-index` flow does not write them: it keeps pending claims in
its `registrations/` directory (§9) and writes the version list, with its owners, only
when the first release is admitted.

**Root overrides.** If the root names owners for a package, they are authoritative and the
version list's owners are ignored. The root uses overrides for transfers, disputes and
takedowns (an empty list authorizes nobody). The root keeps `reserved` and `revoked`.
Overrides are permanent: once the root names owners for a package it never removes that
entry, and a later transfer updates the override list instead. Clients enforce this: a
root whose predecessor overrides a package that it does not override is rejected (`Root`),
like any other invalid successor, including cached roots re-verified at startup. Removing an override would
make clients that never resolved the package while the override was in effect reject the
version list's owners as `Tampered`, because they still remember the owners from before it.

**Client continuity.** A client authorizes a release against the root override if present,
otherwise against the version list's owners, and keeps the owners it has accepted for each
package. A version list whose owners differ from the remembered owners, with no root
override for the package, is rejected (`Tampered`). The only allowed change is closing an
open window: an authorization whose `not_after` is `null` may gain a `not_after`, and the
new `not_after` must be later than the latest signing time of any release of the package
the client has verified. A closure at or before that time would de-authorize a release the
client already accepted, which is a revocation and only the root may do it (through an
override or `revoked`). Adding, removing, replacing or reordering owners, or changing any
other field, is rejected. While a root override for the package is in effect, the client
does not adopt the version list's owners: it keeps the owners it remembered before the
override and records that it has seen an override. A client that remembers no owners and
has never seen an override for the package accepts the signed owners as they are; one that
has seen an override (for example a takedown) applies the continuity rule to its
remembered owners, even if that list is empty.
Locked builds use the same owners: a locked build verifies the package's version list for
its owners but does not require the locked version to be listed.

Security consequence, stated plainly: if the online index key leaks, an attacker can
claim unclaimed names, and can change owners for *fresh* clients that have never seen
the package. Returning clients detect the change, existing lockfiles pin exact record
and archive digests (#33), and every release stays visible in the public Rekor log with
its signer identity. Root keys can revoke, override owners and rotate the index key.

**Ownership transfer and signer rotation.** In a new root, override the package's owners:
close the current authorization by setting `not_after`, and add a new authorization with a
matching `not_before`. Releases signed inside the old window keep verifying. Revoke any
release the old owner should not have published. While the override is in effect, clients
do not apply continuity to the version list's owners and remember them as published.

**Key rotation.** Index keys and Sigstore trust material change through a new root. Root
keys change through a new root signed by both the old and new keys. After a new index key,
the feed is re-signed with `trout registry refresh` (see "Index key rotation" under
[Writing the feed](#writing-the-feed)).

### Writing the feed

The index operator writes the feed with `trout registry apply`, `refresh` and
`generation`; a new feed's first `registry.json` comes from `trout registry init` (see
"Bootstrapping a feed" in §9). `apply` and `refresh` sign with the index key from the `TROUT_INDEX_KEY`
environment variable (never an argument). It must be the one index key of the current
root (threshold 1).

```text
trout registry generation --feed DIR
trout registry apply --feed DIR --registrations DIR --changes FILE --expected-generation N
trout registry refresh --feed DIR --expected-generation N [--expected-feed-digest D]
```

- **Exclusive.** A run holds the lock file `<feed>/../.feed-lock` from reading the feed
  until its last move. The lock is created only if absent and is never taken over. If a
  crashed run left it, an operator removes it by hand.
- **Conditional.** Both commands refuse with `Rollback` and leave the feed untouched unless
  `registry.json` is at generation `N`. They also refuse when `registry.json` names a root
  version newer than the feed's root chain. Every write re-signs `registry.json` with
  generation `N + 1` and the current root version. An unchanged generation means nothing
  changed.
- **Re-admission.** `apply` runs the full admission check again for every release. It
  trusts no earlier job. A version already listed with the same record bytes is a no-op.
  A version listed with other bytes makes the whole apply fail (`Tampered`). A first
  release needs a pending, unexpired registration, and its version list gets
  `owners = [registration owner]`. Existing owners are kept exactly, in order. Yank and
  unyank requests are applied as given, because intake authorizes them from the owner's
  repository. Yanking an unlisted version or unyanking a version that is not yanked is
  `NotFound`. Repeating a yank with the same reason is a no-op.
- **All or nothing, crash-consistent.** Every change is validated before anything is
  written. The new tree is built in `<feed>/../.feed-staging-<pid>` and checked with the
  client. Moving it into place uses hard links and renames, so the staging directory must
  be on the feed's file system; this is checked before staging.
  1. New files under `blobs/` and `releases/` are linked in. These are write-once; other
     existing bytes are `Tampered`.
  2. The live `registry.json` and its `.sig` must still be the bytes that were read
     (`Rollback` otherwise).
  3. Each signed document is replaced, version lists first and `registry.json` last. An
     existing document is replaced in three renames: a transition `.sig` holding the old
     and the new signatures, then the document, then the final `.sig`. A new document
     gets its `.sig` first.

  The feed verifies after every single step. After a crash, it may hold new version lists
  under the old `registry.json`, or a transition `.sig`. Both verify. Unlisted blobs and
  records are not selectable, and the next run reuses them.
- **Expiry.** Writes set `registry.json` to expire after 7 days and version lists after
  30 days. `refresh` re-signs each version list that is within half its lifetime of
  expiry, or already expired. It re-signs `registry.json` whenever it writes anything, and
  also when `registry.json` is itself due or names an older root than the feed's. A
  re-signed document's generation goes up by one, and its expiry and signature change. In
  `registry.json`, `root_version` also changes. Nothing else changes.
- **Claims.** After a successful `apply`, the CLI deletes `registrations/<name>.json` for
  each name the apply listed for the first time. It deletes the file only if it is a
  regular file inside `--registrations`.
- **Feed digest.** `generation` prints two lines: the generation, then
  `feed-digest sha256:<hex>`. The digest covers `registry.json` and every version list
  under `index/` (not signatures or roots). Sort the documents by relative path in byte
  order. For each one, write `<path>\n<lowercase hex SHA-256 of its bytes>\n`. The digest
  is `sha256:` followed by the lowercase hex SHA-256 of the concatenation. `refresh
  --expected-feed-digest D` recomputes it under the feed lock, over the exact bytes it
  re-signs, and refuses with `Tampered` (writing nothing) unless they hash to `D`. On a
  normal refresh the flag is optional; when given, it is checked.
- **Index key rotation.** `apply` and `refresh` walk the feed's root chain the way a
  client does: `root/1.root.json` as the anchor, then each successor. The feed's signed
  documents normally verify under the current root's index keys. Right after a root that
  changes the index key, they verify only under the previous root's keys. They are
  accepted that way only when the previous root is the one the current root directly
  succeeds in the verified chain, and when `registry.json` names exactly that previous
  root's version. Documents signed by any other key are refused (`Signature`). In this
  state:
  - `generation` still reports the generation and the feed digest.
  - `refresh` requires `--expected-feed-digest D`, and refuses (`Signature`) without it.
    It treats every signed document as due. It re-signs `registry.json` and every version
    list with the new key in one write, each with its generation up by one. Clients that
    cached the old signatures accept the new documents because the generations went up.
    It prints to stderr what it re-signed: each package with its owners and versions, and
    the blob routes. Review that before publishing.
  - `apply` refuses (`Signature`) and changes nothing. Its message says to run `refresh`
    with the new key first. After the re-sign, apply from the generation `refresh` wrote.

  **Trust assumption.** The re-sign puts whatever the old key signed under the new key.
  Anyone who holds the old key and can write to the working copy before the refresh
  could add version lists (squatting names), rewrite owners or versions, or change
  `blob_routes`. The generation, `root_version` and expiry checks do not catch this. Only
  the digest does, and only if `D` comes from a trusted copy:
  - Take `D` from a working copy held since before the old key could have been exposed,
    or check the copy against a known-good snapshot (for example a signed commit) first.
  - Never re-sync the working copy from the feed host between the decision to rotate and
    the refresh.
  - If the rotation is because the index key was compromised, rebuild `D` from a trusted
    commit made before the compromise, never from the current feed.
  - If a rotation refresh crashes part-way, the working copy no longer hashes to `D`. Take
    a new `D` from the same working copy only if it has stayed under your control.

  Between publishing the new root and the re-sign, clients refuse the feed, because its
  documents do not verify under the new root. So both go out together:

  1. Run `trout registry generation --feed DIR` on the trusted working copy. Record the
     generation `G` and the digest `D`.
  2. Generate the new index key (`trout registry keygen`). Write root `N + 1` naming it,
     and sign it with a threshold of both the old and the new root keys
     (`trout registry root new | sign | check`).
  3. In the feed's working copy, add `root/<N+1>.root.json` and its `.sig`. Do not
     publish yet.
  4. Run `TROUT_INDEX_KEY=<new key> trout registry refresh --feed DIR
     --expected-generation G --expected-feed-digest D`. The old key is refused, because it
     is not an index key of root `N + 1`.
  5. Review the summary on stderr. Then publish the new root and the re-signed documents
     in one change.
  6. Retire the old index key.

  Rotate one root at a time. If two roots that each change the index key are published
  before a re-sign, the feed is still signed by root `N`'s key and root `N + 2` does not
  directly succeed root `N`, so the feed is refused. Likewise, if `registry.json` still
  names an older root than the previous one, it is refused: refresh under each root
  before publishing the next.

`--changes FILE` is a canonical JSON array (§3) of change objects. Each object has exactly
these fields; unknown and missing fields are refused:

```json
{"archive":"a.tar","bundle":"b.sigstore.json","kind":"release","record":"r.json","registration":"NAME","tag":"v0.1.0"}
{"kind":"yank","name":"NAME","reason":"TEXT","version":"0.1.0"}
{"kind":"unyank","name":"NAME","version":"0.1.0"}
```

`registration` is optional. It names `<registrations>/<NAME>.json`, and a missing file
means no claim. `record`, `bundle` and `archive` are paths relative to the changes file's
directory. Absolute paths, `.` and `..` segments, and symlinks are refused.

## 9. Publishing and admission

Package authors publish by pushing a tag; they never hold an index key. The index
operator's repository, [`petal-labs/trout-index`](https://github.com/petal-labs/trout-index),
admits releases and writes the feed. Its
[PUBLISHING.md](https://github.com/petal-labs/trout-index/blob/main/PUBLISHING.md) walks an author
through registering a name and releasing, and its
[POLICY.md](https://github.com/petal-labs/trout-index/blob/main/POLICY.md) states naming, yank and
takedown policy.

**Author commands.**

```text
trout publish --dry-run [--json] [--out DIR] [--manifest PATH] [-p PKG]
trout publish --stage-only --out DIR [--json] [--manifest PATH] [-p PKG]
trout publish --init-workflow
trout publish --yank VERSION --reason TEXT
trout publish --unyank VERSION
```

`--dry-run` runs the gates and reports the deterministic archive and release record without
writing a release. The archive, as a whole `.tar` with headers and padding, may be at most
64 MiB (`trout_registry::publish::MAX_ARCHIVE_BYTES`), the same cap `trout-index` applies to
the release asset; staging refuses a larger one. `--stage-only` writes the staged package to `--out`. `--init-workflow` writes
the `publish.yml` template. `--yank` and `--unyank` edit `.trout/yanks.toml` in the package
repository; the author commits it to the default branch. The package must be at the root
of its git repository: `--init-workflow`, `--yank` and `--unyank` refuse a package in a
subdirectory or a workspace member, because the owner identity names the workflow at the
repository root and intake reads `.trout/yanks.toml` there. The workflow path registered
with `trout-index` must match the workflow file's path (by default
`.github/workflows/publish.yml`). Without a mode flag, `trout publish`
explains that publishing happens by pushing a `v<version>` tag.

**Flow.** A name is claimed with an issue form in `trout-index`, which records a pending claim
(`registrations/<name>.json`, valid for 30 days). The package's `publish.yml` runs on the tag,
builds the archive and record, and signs the record with Sigstore from the package's own
workflow. Intake finds the GitHub Release, `trout registry admit` re-verifies it, and
`trout registry apply` writes the feed (§8). The first admitted release turns the pending claim
into the version list's `owners`.

**Admit verdict.** `trout registry admit` prints a JSON verdict. **Branch on `status`, not on
`ok`.**

| `status` | Exit | Meaning |
| --- | --- | --- |
| `admitted` | 0 | The release is new and every requested check passed. |
| `already_listed` | 0 | The version is already in the feed with the same record bytes. Nothing to do: it is a no-op, and no gates ran. |
| `rejected` | 1 | A check failed. `errors` says which. |
| `error` | 3 | Admission could not decide, for a reason that is not the release's fault: the feed's root is not fresh, the feed, registrations or input files cannot be read, a temporary directory cannot be created, or this build cannot produce the pinned toolchain values (unknown build commit, or no cvc5 whose version can be read). Retry later; do not reject the release. `record_sha256` is `null` if the record file could not be read. |

Usage errors (unknown or missing flags) also exit 1, without a verdict.

- `ok` is `true` for both `admitted` and `already_listed`, so it cannot tell a new release from
  one that was skipped. It is `false` for `rejected` and `error`.
- `--gates static` runs no package code. It re-stages the archive and compares every record
  field with values derived from it.
- `--gates test` runs `trout test` on the package. It does not compare the record with the
  archive, so `ok: true` with `--gates test` says nothing about the static gates. Admission
  needs both, as separate jobs.
- `gate_results` reports `fmt`, `check`, `verify` and `test` as `true`, `false` or `null`
  (not run).

**Packages with registry dependencies.** A package may depend on other `trout:public`
packages. The publish gates (`--dry-run`, `--stage-only` and the gate job) resolve and
accept them exactly as `trout fetch` does (§10): signed metadata, MVS, integrity, the
grant review (`E0179`), the checker, the record comparison and local verification. The
package's own `trout.toml` grants apply. For the test gate, registry `[dev-dependencies]`
are resolved and accepted too. The record's `dependencies` list the requirements as
written. Its `effects`, `ffi` and `unverified` describe the package's own code only, so
they do not depend on the versions the publisher resolved. When the configured registry
cannot be reached or used, the gates report `could not reach the registry: …` and fail no
gate.

Admission (`trout registry admit`) resolves registry dependencies only from `--feed`,
offline. It never uses the network or the operator's registry cache: each run gets a
fresh cache. A dependency that is not admitted yet, or only yanked, rejects the release,
because a publish is a new resolution. A revoked one always rejects. Before any resolver
runs, admission refuses with `E0520`:

- an archive `trout.toml` whose name, version or dependency edges differ from the record;
- a `[workspace]` table;
- a `git` or `path` dependency, including in `[dev-dependencies]`.

The exit status says whose fault a failure is. A failure of the release, or of resolving
and accepting its dependencies, is `rejected` (exit 1). A fault of the index or the
machine is `error` (exit 3): transport and local-state errors, and, under the feed
origin, a malformed, badly signed, rolled-back, expired or mismatching feed document or
blob. Such a failure reads `the index's feed could not be used: …`; a fresh cache that
cannot be created reads `could not create a temporary cache: …`.

**Signed-tag binding.** When the signing certificate names a git tag
(`...@refs/tags/<tag>` on GitHub Actions), that tag must be `refs/tags/v<version>` of the record
and equal the intake tag. A signature from one tag's run therefore cannot authorize a record
for another version. This covers only workflows in the package's own repository. A certificate
for a *reusable* workflow names the called workflow's ref, which is not the package's release
tag, so such a signer fails the check. A root override that names a tag-pinned reusable
workflow as an owner identity would be rejected for the same reason, so overrides must name
a workflow in the package's own repository.

**Operator checks.**

```text
trout registry register-check --feed DIR --registrations DIR --name N --repository OWNER/REPO [--workflow W]
trout registry expired-claims --feed DIR --registrations DIR
trout registry yanks --file PATH
```

- `register-check` validates a claim against the feed and the root and prints the pending
  claim's JSON.
- `expired-claims` prints a canonical JSON array of the names in `--registrations` that are
  not listed in the feed and are at least 30 days old, so the operator can delete them.
- `yanks` validates a package's `.trout/yanks.toml` (at most 64 KiB, UTF-8) and prints its
  entries as a canonical JSON array of `{"reason","version"}` objects, sorted by version.
  Reasons may not contain control, separator or bidirectional characters, so the output is
  safe to print.

**Bootstrapping a feed.** `apply`, `refresh` and `generation` all need an existing
`registry.json`. The operator writes the first one once, locally, with the index key in a
file:

```text
trout registry init --feed DIR --key FILE
```

- `DIR` must already hold the root chain: `root/1.root.json` and its `.sig`, and any
  successors. `init` verifies the chain the way `apply` does. The current root must not
  be expired, and `FILE` must hold its one index key (threshold 1). The key file is
  loaded like `root sign --key`: a regular file with mode `0600`, never printed.
- It refuses (`Publish`, `E0520`) and changes nothing when the feed already has
  `registry.json` or any version list. Continue such a feed with `apply` or `refresh`.
- A `registry.json.sig` without `registry.json` (and without version lists) is left over
  from an interrupted `trout registry init`. `init` refuses (`Publish`) and says so:
  remove the `.sig` and run `init` again.
- It writes `registry.json` at generation 1, with no blob routes, naming the current root
  version and expiring 7 days later, signed with the index key. It takes the feed lock and
  uses the same staged, client-verified move as `apply` (the `.sig` first, then the
  document).
- It prints what `generation` prints: `1`, then `feed-digest sha256:<hex>`.

The steps, from nothing to a feed that CI can write:

1. Generate the root keys and the index key: `trout registry keygen --out FILE` for each.
2. Write the root policy and create root 1:
   `trout registry root new --policy FILE --out 1.root.json`.
3. Sign it with enough root keys to meet the threshold:
   `trout registry root sign --root 1.root.json --key FILE`, once per key.
4. Check it: `trout registry root check --root 1.root.json`.
5. Copy `1.root.json` and `1.root.json.sig` into `feed/root/`.
6. Write the first `registry.json`:
   `trout registry init --feed feed --key index.key`.
7. Upload the index key as the CI secret that becomes `TROUT_INDEX_KEY`.
8. Delete the local index key file.

## 10. Consuming packages

A version-only dependency resolves from `trout:public`. The signature authenticates the
bytes and nothing more: every value the record claims about the code is derived again
from the archive and compared, every proof obligation is verified locally, and only the
root `trout.toml` grants capabilities and trust.

### Manifest and lock

```toml
[dependencies]
trout-http = "1.3.0"                                       # registry = "trout:public"
trout-json = { version = "0.4.0", registry = "trout:public" }
```

The optional `registry` key may only name `trout:public`. Any other id is refused with
`E0170`. `registry` cannot be combined with `path`, `git` or `workspace`. Requirements keep
the existing forms: `^x.y.z`, `x.y.z` and `>=x.y.z` mean a compatible minimum, `=x.y.z`
an exact version.

`trout.lock` is now version 2. Trout reads versions 1 and 2, always writes 2, and refuses
a higher version with `E0172`. A version 1 lock with only path and git entries keeps
working, and its entries convert unchanged. A registry entry has:

```toml
[[package]]
name = "trout-http"
version = "1.3.0"
source = "registry+trout:public"
record_sha256 = "<64 lowercase hex>"
archive_sha256 = "<64 lowercase hex>"
source_hash = "…"
spec_closure_hash = "…"
allow_effects = ["Net"]
trusted = false
ffi_libs = []
dependencies = []
```

`record_sha256` is the digest of the signed release record bytes and `archive_sha256` the
archive digest. Both are covered by `lock_hash`. A registry entry whose digests are missing
or not 64 lowercase hex characters, or digests on a non-registry entry, is refused with
`E0171`. `spec_closure_hash` is the consumer's own value, never the publisher's.

### Resolution

Registry versions resolve with the existing minimal version selection. MVS takes the
version lists from signed metadata and the dependency edges from the signed records,
fetching records only for versions it considers.

- A compatible lock pin is kept. `trout update` moves it. For example, with minimums
  `1.1.0` and `1.3.0` and `1.4.0` published, a fresh resolve selects `1.3.0`, and
  `trout update` can move to `1.4.0`.
- A yanked version is never newly selected. An existing lock on it keeps working, online
  and offline. A requirement that only yanked versions match is refused with `E0173`.
- A revoked version is never available, locked or not.
- A registry package's dependencies are registry dependencies, because records allow only
  same-registry edges. Path and git packages may depend on registry packages. A name
  required both from the registry and from a path or git source is refused with `E0174`,
  showing the dependency path to each.
- A resolved release whose registry id, `record_sha256` or `archive_sha256` differs from
  `trout.lock` is refused with `E0175`, naming the package and the field.

### Materialization

Only the selected versions' archives are downloaded. For each selected registry package:

1. The release is authenticated: against the lock digests when locked (yanks ignored,
   revocation enforced), otherwise as a new release (publisher authorization, signature,
   Sigstore evidence).
2. The archive is fetched with its size and SHA-256 checked, or read from the blob store.
3. It is extracted into staging under the expected `<name>-<version>/` root, with the
   safe-extraction limits. Build scripts are refused.
4. The tree hash must equal `source_tree_hash`, and the archive manifest's name, version
   and dependency edges must equal the record. A difference fails with `E0520`, naming the
   field and both values. On success the directory moves into the source cache by rename.
5. A declared `proof_manifest` must be present and match its digest. Its contents are
   never used.

### Acceptance by command

A registry package is accepted only after these steps pass, in order:

1. The checker runs over the workspace, with grants from the root manifest only.
2. The record comparison (`E0176`) runs: the `effects`, `ffi` and `unverified` the
   package's own non-test code declares must equal the record's.
3. The local verifier proves every obligation of every registry package that is new or
   changed compared with `trout.lock`. Every registry package that depends on a changed
   package, directly or transitively, is verified again too.

An `unknown` or `refuted` obligation is refused with `E0177`, naming the package, module,
symbol and obligation. `E0177` also refuses a registry package that makes an
`@test`/`@sim_test` item `pub`. Obligations that need cvc5 when none is installed are
refused with `E0178`, which is never a warning. Shipped proofs (a declared bundle, or
`proofs/*.alethe` in the archive) of a registry package are only integrity-checked. They
never discharge an obligation (bundles are used only for path, git and workspace
packages, and only for their own obligations), and nothing is promoted from `unknown`, `refuted`, FFI or `@unverified` to
proven.

| Command | Registry access | Writes | What runs for registry packages |
| --- | --- | --- | --- |
| `trout add` | yes, unless `--offline` | `trout.toml` and `trout.lock`, on full success | grant review; resolve; materialize; full acceptance |
| `trout update [pkg...]` | yes, unless `--offline` | `trout.lock` (and `trout.toml` with grant flags), on full success | grant review; resolve; full acceptance of new or changed packages; unchanged pins are re-authenticated |
| `trout remove` | yes, unless `--offline` | `trout.toml` and `trout.lock`, on full success | resolve; full acceptance |
| `trout fetch` | yes, unless `--offline` | `trout.lock`, on full success | resolve; full acceptance |
| `trout fetch --locked` | yes, unless `--offline` | nothing | authenticate exactly the lock; materialize; record comparison |
| `trout vendor` | yes, unless `--offline` | `trout.lock` and `vendor/`, on full success | as `trout fetch` (as `fetch --locked` with `--locked`), then export (below) |
| `trout check`, `verify`, `build`, `run`, `test` (`--locked`) | yes, to refresh signed metadata and fetch missing blobs, unless `--offline` | nothing | authenticate (against the lock when there is one); materialize; checker; record comparison. `verify` then verifies every obligation; the others keep their existing behavior |

`trout.toml` and `trout.lock` are written only at the end of a fully successful run, by
atomic replace. On any failure both are unchanged, and nothing in staging is promoted.
`--locked` without a lock, or with a lock that does not satisfy the manifest, fails as
before.

**Compared fields.** These record fields are compared exactly with locally derived
values: the archive digest and size, `source_tree_hash`, the manifest name, version and
dependency edges, `effects`, `ffi` and `unverified`. These are never compared:
`spec_closure_hash`, `proof_counts`, `toolchain` and `verifier_profile`. They depend on
the publisher's verifier, cvc5 and resolved dependency versions, and the source they
come from is already pinned by the tree hash. The review shows them as publisher claims,
never trusted.

### Grant review

Before any archive is downloaded, `trout add` and `trout update` compare the `effects`,
`ffi` and `unverified` the selected records declare with the root manifest's grants. A
missing grant refuses the command with `E0179`, changes nothing, and prints a review:

```text
error [E0179]: registry packages need 2 grant(s) that the root `trout.toml` does not hold; nothing was changed
registry packages:
  trout-http 1.3.0
    effects: Net
    ffi: (none)
    unverified: (none)
    proofs (publisher claim, not used for decisions): 12 of 12 obligations proved
  …
missing grants:
  effect `Net` for `trout-http`, required by app → trout-http
  FFI trust for `trout-tls`, required by app → trout-http → trout-tls
re-run with: trout add trout-http@1.3.0 --allow trout-http:Net --trust-ffi trout-tls
```

- `--allow <pkg>:<Effect>` grants an effect. For a dependency the root names, it goes into
  that dependency's `allow_effects`; for any other package, into `[capabilities] <pkg>`.
- `--trust-ffi <pkg>` and `--trust-unverified <pkg>` write `[trust].ffi` and
  `[trust].unverified`.
- Each flag can be repeated, and the flags write exactly the stated grants. They must
  cover every missing grant. A partial grant, a flag naming a package outside the graph,
  or an unknown effect is refused, and nothing is written.
- Only `trout add` and `trout update` take these flags. `fetch`, `build` and `verify`
  never widen grants and never prompt; `trout build` and `trout verify` refuse the flags.
- `--json` prints the same review: `{"ok": false, "error": {"code": "E0179", "message"},
  "review": {"packages": [...], "missing": [...]}, "rerun", "hint"}`. Each package has
  `name`, `version`, `effects`, `ffi`, `unverified` and `publisher_claims`
  (`proof_obligations`, `proof_proved`). Each missing grant has `package`, `kind`
  (`effect`, `ffi` or `unverified`), `effect` for an effect, `path` and `flag`.
- When the edited manifest is a workspace member, `rerun` is `null` and `hint` names the
  root manifest that must hold the grants.
- Record text in the review is escaped. A record whose `ffi` or `unverified` entries are
  not plain library or symbol names (1 to 256 ASCII characters of `A-Z a-z 0-9 _ . : + -`)
  is refused.

The early review compares records only. The checker on the extracted source is still the
authoritative check, and `E0176` fails a record that under-declares.

### Test items

`@test` and `@sim_test` code is not verified, so only test code may use it. A reference
from non-test code to a test item is refused with `E0318`. Non-test builds (`trout build`,
`trout run`) and verification strip test items entirely. A registry package may ship tests,
but its test items must not be `pub` (`E0177`). Every callable is defined once wherever
a call or a verdict picks one definition by name, test code included (`E0319`): top-level
functions, `trusted extern` functions, a type's members, and receiverless impl functions
called by one path (`S::new` in two `impl S` blocks). Receiverless functions of one name on
different types (`S::new`, `T::new`) are distinct. A reference that could mean several
receiverless functions or spec declarations (a bare `new` they share) is refused. A test member that shadows a method would
otherwise lend its unverified contract to callers of the method the build runs.

### Cache and state

Everything lives under `<cache>/registry/`. `<cache>` is `--cache-dir` (on commands that
accept it), else `TROUT_CACHE_DIR`, else `~/.trout/cache` (under `HOME`, or `USERPROFILE`).
If that directory cannot be created, `<cache>` is `trout-cache` in the system temporary
directory:

| Path | Contents |
| --- | --- |
| `trout-public/state/` | The client's verified metadata and rollback state (§7). |
| `blobs/sha256/<aa>/<hex>` | Archives and declared proof bundles, written only after their size and digest match the signed record. |
| `staging/<unique>/` | Where archives are extracted and checked. Always removed; never read by resolution or the checker. |
| `src/<name>-<version>-<archive8>/` | The immutable source cache, entered only by rename from staging. `<archive8>` is the first 8 hex digits of the archive SHA-256. |
| `.lock` | An exclusive lock held while the blob store and source cache change. |

The source cache means integrity-verified, not accepted. It holds no verdicts: grants,
checker results and proof results are recorded only in the workspace's `trout.lock`. A
directory whose later workspace checks fail stays, because it cannot change any outcome.
A warm cache gives the same verdict as a clean run.
Every use of a cached directory checks its tree hash again. A directory that no longer
matches fails with `E0510` and must be removed.

The origin is `https://petal-labs.github.io/trout-index/` unless `TROUT_REGISTRY_ORIGIN`
names an `https://` URL or a local feed directory. The override never replaces the trust
anchor: the embedded `registry/trout-public/1.root.json` and its `.sig`. The client walks
newer roots from there and keeps the rollback protection of §7.

### Offline and revocation

With `--offline`, the client never touches the network. It reads only its verified state
and the blob store. If the workspace has a vendored feed (`vendor/registry/trout-public/`),
that feed is imported first. Each document is verified from the anchor as an online fetch
would be, except for expiry. A vendored document no newer than the cached state is
skipped, so a newer cached root, and its revocations, still apply. Records, bundles and
blobs are imported by digest. Only the default `<workspace root>/vendor/registry/trout-public/`
is imported: a tree written with `trout vendor -o elsewhere/` is not.

Offline, revocation is known only as of the newest root available locally. Before the
first registry package is used, the run says which one:

```text
revocations as of root <n> (expires <date>)
```

A revocation published after that root is invisible until the next online run. Yanks
never affect locked builds.

Online, when every origin is unreachable, a locked run falls back to the cached metadata
with a warning that revocation status could not be refreshed. The cached root,
`registry.json` and version list must still be unexpired. Otherwise the run fails and
`--offline` is needed. Integrity failures (digest, signature, revocation) never fall back.

### Vendor

`trout vendor` writes registry packages as signed metadata and archives only, never as
plain source copies. `vendor/registry/trout-public/` is a feed: the root chain up to the
client's newest root, `registry.json` and its `.sig`, each used version list with its
`.sig`, each used record and Sigstore bundle, and each archive and declared bundle at its
relative `blobs/sha256/<aa>/<hex>` path. Path and git packages are vendored as before.

`vendor/vendor.toml` lists each registry package with `name`, `version`, `source`,
`registry_id`, `record_sha256` and `archive_sha256`. When `trout.lock` has no entry for a
registry package, these pins act as the lock. A `vendor.toml` pin that disagrees with
`trout.lock` is refused as tampered (`L0201`).

The new vendor directory is staged under `<workspace>/target/` (or beside the output
directory when it is outside the workspace), then replaces `vendor/`. A `target` that is
not a real directory of the workspace (for example a symlink) is refused with `E0150`. A
failed vendor leaves `trout.lock` and `vendor/` unchanged.

On a clean machine with no network and an empty cache, these succeed from vendored
material: `trout fetch --locked --offline`, `trout verify --locked --offline` (with cvc5
if the obligations need it), and a locked offline build.

### Package names

Every package name and dependency alias in `trout.toml` must be 1 to 64 lowercase ASCII
letters, digits, `-` and `_`. It must start with a letter or digit, must not end with `-`
or `_`, and must not contain `--`. Anything else is refused with `E0149`. Registry names
(§1) are the subset that starts with a letter and has no `_`. `trout new` and `trout init`
refuse a directory name that is not a valid package name, and suggest a valid one.

### Diagnostic codes

| Code | Meaning |
| --- | --- |
| `E0170` | `registry` names an id other than `trout:public`. |
| `E0171` | A `trout.lock` registry entry has missing or malformed digests, or a non-registry entry has digests. |
| `E0172` | `trout.lock` was written by a newer trout. |
| `E0173` | Only yanked versions match a requirement. |
| `E0174` | One name is required both from the registry and from a path or git source. |
| `E0175` | A resolved release's registry id or digests differ from `trout.lock`. |
| `E0176` | The package source's `effects`, `ffi` or `unverified` differ from its signed record. |
| `E0177` | Local verification failed (an `unknown` or `refuted` obligation, a `pub` test item, or a package no member loads). |
| `E0178` | Verification needs cvc5 and none is installed. |
| `E0179` | Grants are missing; the review and the `re-run with:` line follow. |
| `E0318` | Non-test code references a test item, or a `spec` is marked as test code. |
| `E0319` | A callable is defined more than once where one definition is picked by name (test code included): two functions or `trusted extern` functions of one name, an extern and a function of one name, two members of one type, or two receiverless impl functions called by one path. It also refuses a reference that could mean several receiverless functions or spec declarations. Receiverless functions of one name on different types are accepted. |
| `E0520` | The archive's tree hash, manifest name, version or edges differ from the record, or the archive manifest has a dependency that is not on the record's registry; at admission also a `[workspace]` table or a non-registry dev-dependency. |
| `L0201` | A `vendor.toml` registry pin disagrees with `trout.lock`. |
| `E0149` | An invalid package name, or a malformed grant flag. |

Registry errors met while consuming (`E0504` substitution, `E0505` signature, `E0507`
expiry, `E0510` digest, `E0514` revoked, `E0516` not found, `E0517` transport, `E0518`
state, `E0519` archive) keep their §1–§8 meanings.

## 11. Conformance tests

`cargo test -p trout-registry` exercises the example feed and these cases: resolution from
metadata alone; two origins producing identical identities and lock inputs; origin
failover; substitution of registry, package, version, archive and signer; altered
metadata; normalization collisions; missing required and unknown critical fields; wrong
workflow, repository and issuer; untrusted CA; missing inclusion proof or SET; bad
checkpoint or SET signatures; expired metadata; replayed and equivocating generations;
yanked and revoked releases; root rotation; ownership transfer through a root override;
index-signed owners, owner continuity and closing an owner window. A real Sigstore staging
bundle checks wire-format compatibility.

Consumption (§10) is covered by `crates/trout-registry/tests/consume.rs`,
`crates/trout-check/tests/registry_resolve.rs` and `crates/trout-cli/tests/phase19_registry.rs`.
They use fixture feeds served through `TROUT_REGISTRY_ORIGIN` as a local directory, so no
test needs the network. The cases include the MVS example above, a changed archive byte, a
stripped or modified declared bundle, a record signed by the wrong identity, a modified
dependency edge, an inconsistent effect summary, a refuted obligation, an `unknown` obligation (`E0177`), an obligation that needs cvc5 when none is installed (`E0178`), a spec function implemented only by test code (`E0177`), shipped or source-cache `proofs/*.alethe` of a registry package (ignored by `add`, `verify --locked` and `build --locked`), a
transitive `Net` escalation, unapproved FFI and `@unverified`, a revoked locked version, and
a yanked locked version, which succeeds. Each failing case leaves `trout.lock`,
`trout.toml` and the source cache unchanged and removes its staging directory.

The example feed is generated deterministically:

```bash
cargo run -p trout-registry --features testkit --example gen_fixtures -- crates/trout-registry/tests/fixtures/feed
```

Its documents expire in 2027; the tests use a fixed clock.
