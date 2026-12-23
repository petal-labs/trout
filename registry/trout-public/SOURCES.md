# trout:public root 1: sources

`1.root.json` and `1.root.json.sig` are the client trust anchor for the `trout:public`
registry, whose feed is published from
[petal-labs/trout-index](https://github.com/petal-labs/trout-index) at
<https://petal-labs.github.io/trout-index/>. They are byte-identical to
`feed/root/1.root.json(.sig)` in that repository.

- Root keys: threshold 2 of 3. The signatures in `1.root.json.sig` are by key ids
  `88f1899f804bd0c02c689a7e15ab2774070ec3d600afe5fc4018b87ba7858fe3` and
  `334c23dde1477bd8b08dae7fdfa2bbae1e8c1914159ab31d30560867e329c3d9`. The private keys
  are held offline by the maintainer. This root is provisional and is rotated to a
  ceremony root before v0.3.0.
- Index key: threshold 1, key id
  `3efd9317bc70b740512e5e04b16e189ba5801549d56117d285ccc23dace2b6d6`. It is held only as
  the `TROUT_INDEX_KEY` secret of trout-index's `index` environment.
- Expires: 2027-12-23T00:00:00Z.
- Sigstore trust (`fulcio_certs`, the Rekor v1 public key): taken from
  `trusted_root.json` in Sigstore's TUF repository. It was fetched from
  `https://raw.githubusercontent.com/sigstore/root-signing/main/targets/trusted_root.json`
  on 2026-12-23. Its SHA-256 is
  `6494e21ea73fa7ee769f85f57d5a3e6a08725eae1e38c755fc3517c9e6bc0b66` (6787 bytes). That
  matches the `trusted_root.json` entry of `targets.json` version 14 at
  `https://tuf-repo-cdn.sigstore.dev` (snapshot version 166).
- Rekor v1 origin: `rekor.sigstore.dev - 4550998590437189948`, the first line of
  `signedTreeHead` from `https://rekor.sigstore.dev/api/v1/log` on 2026-12-23.
- OIDC issuer: `https://token.actions.githubusercontent.com`.
- Built with `trout registry root new` from trout
  `6fa1b0ad4488ae56f13bd5116057c0a2ae23fec1`. `trout registry root check --root
  1.root.json` passes.
