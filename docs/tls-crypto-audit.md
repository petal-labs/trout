# TLS and cryptography in the Trout standard library

Trout now exposes streaming SHA-256, ChaCha20-Poly1305, HMAC-SHA-256, HKDF-SHA-256, live secure randomness and native TLS 1.3 clients and servers. The initial audit below records the starting point at `cb8e612`. [Standard library guide](standard-library.md#streaming-sha-256)

## Implementation update

| Roadmap item | Current status |
| --- | --- |
| Live entropy | `crypto::secure_fill` uses the OS random source on native targets and `random_get` on WASI Preview 1. Errors clear the destination. Simulation always reports entropy unavailable. [Public API](../std/crypto.tr) |
| Streaming digest | A pool-owned SHA-256 stream uses RustCrypto to absorb binary chunks and return a 32-byte digest. Cranelift and LLVM tests cover the empty message, updates spanning a 64-byte block boundary, and one million `a` bytes supplied from a reusable buffer. [Public API](standard-library.md#streaming-sha-256) · [Test vectors](../crates/trout-cli/tests/fixtures/crypto/sha256_stream.tr) |
| Application MAC and key derivation | RustCrypto supplies HMAC-SHA-256 generation and full-tag verification, and HKDF-SHA-256 extract and expand. The public API tests cover all seven RFC 4231 SHA-256 cases and all three RFC 5869 SHA-256 cases on Cranelift and LLVM. [Public API](standard-library.md#message-authentication-and-key-derivation) · [RFC vectors and boundary tests](../crates/trout-cli/tests/fixtures/crypto/sha256.tr) |
| Authenticated encryption | RustCrypto supplies ChaCha20-Poly1305 with a caller-managed 96-bit nonce and a full 128-bit tag. Cranelift and LLVM tests seal and open both RFC 8439 AEAD vectors and reject changes to the ciphertext, tag, and associated data. [Public API](standard-library.md#authenticated-encryption) · [RFC vectors and rejection tests](../crates/trout-cli/tests/fixtures/crypto/chacha20_poly1305.tr) |
| Authenticated client | rustls with the AWS-LC provider implements TLS 1.3. The pool owns the linear stream. Connections verify the peer's name, chain and validity against platform roots or a caller-supplied DER root. The reactor drives the TCP connection and TLS handshake under a single deadline. [Public API](../std/tls.tr) · [Runtime integration](../crates/trout-runtime/src/network/tls.rs) |
| TLS server | A pool-owned listener loads a PEM chain or DER certificate and a matching private key from bytes or files before binding. Each accepted stream completes its own TLS 1.3 handshake using the listener's hybrid policy. [Server API](standard-library.md#tls-servers) · [Identity loading](../crates/trout-runtime/src/network/tls/identity.rs) |
| Mutual TLS | Clients can present a certificate chain and matching key. A mutual listener requires a client certificate and verifies it against explicit trust anchors before returning a stream. Both roles accept credentials from memory or files. [Mutual TLS API](standard-library.md#mutual-tls) |
| Peer identity | Either endpoint can copy the verified leaf and selected intermediates into a Trout pool and inspect the leaf's typed subject alternative names. An anonymous client has no peer identity. [Peer identity API](standard-library.md#identifying-an-authenticated-peer) |
| Client authorization | A mutual TLS listener can allow one or more exact SPIFFE URIs. Every accepted stream has a verified client leaf with at least one listed URI SAN. Trusted clients with only unlisted URIs or no URI SAN receive the TLS alert `access_denied`. [Public API](standard-library.md#requiring-a-client-spiffe-uri) · [Hybrid mutual TLS tests](../crates/trout-cli/tests/tls/mutual.rs) |
| Hybrid key exchange | The default offers X25519MLKEM768 first. Callers can require that group and inspect the negotiated IANA identifier with either server-only or mutual authentication. [Policy and negotiated group](../std/tls.tr) |

On x86-64 Linux, Trout clients built with Cranelift and LLVM exchanged binary data with OpenSSL 3.5.8 using both X25519MLKEM768 and classical X25519. Both rejected a TLS 1.2-only peer, a wrong server name, and a classical-only peer under `RequireHybrid`. The loopback regression suite also checks platform and explicit roots, an unrelated CA, expiry, truncated EOF, handshake and read timeouts, and socket cleanup after cancellation. [Native integration tests](../crates/trout-cli/tests/std_tls_crypto.rs)

WASI Preview 1 supplied live entropy through the public API. Freestanding Wasm returned `EntropyUnavailable` and cleared the buffer. TLS reported `Unavailable` on both targets. [Wasm integration tests](../crates/trout-cli/tests/wasm_run_test.rs)

Trout clients and servers built with opposite native backends exchanged binary data and agreed on X25519MLKEM768 in both pairings. OpenSSL 3.5.8 clients negotiated hybrid and classical TLS 1.3 with each Trout server and were rejected when their offers failed the configured policy. The regression suite also checks the transmitted certificate chain, TLS 1.2 rejection, listener reuse, mismatched credentials, and cleanup after accept cancellation or timeout. [Trout server integration tests](../crates/trout-cli/tests/tls/server.rs)

With hybrid exchange required, both Trout backend pairings authenticated a client through an intermediate CA and exchanged application data. The server rejected a missing certificate, an unrelated issuer, an incomplete chain, and a leaf restricted to server authentication. The client also rejected a wrong server name and an unrelated server CA. An independent OpenSSL 3.5.8 server distinguished the untrusted chain from the omitted certificate. In the reverse direction, each Trout server sent the TLS alert `certificate_required` for a missing certificate and `unknown_ca` for an untrusted issuer. [Mutual TLS tests](../crates/trout-cli/tests/tls/mutual.rs)

Both Trout backend pairings exposed the authenticated client's exact DER path and typed SANs over X25519MLKEM768. The tests cover an unrelated certificate and root sent alongside the valid chain, names on the intermediate, a leaf without SANs, an anonymous connection, and access to the snapshot after closing the stream. [Peer identity tests](../crates/trout-cli/tests/tls/peer.rs)

The remaining roadmap covers application signatures, including post-quantum signatures. Live TLS on Wasm also needs a transport supplied by the host.

## Support at the audited revision `cb8e612`

| Area | Implemented behavior | Gap |
| --- | --- | --- |
| Digests and encodings | `hash::sha256` and `sha256_hex` hash a complete `Bytes` value and allocate the digest in the caller's pool. FNV-1a serves non-cryptographic hashing, CRC32 serves as a checksum, and hex and Base64 encode bytes. | There is no public streaming digest, keyed MAC, key derivation, authenticated encryption, or sign/verify API. [Hash](../std/hash.tr) · [Encoding](../std/encoding.tr) |
| Randomness | `rand::fill` reports whether it filled the entire buffer. The native runtime reads `/dev/urandom`. The simulator uses seeded SplitMix64. Live entropy returns failure on WASI Preview 1 and freestanding Wasm. | `! Rand` covers both OS and replayable randomness. A caller generating a key cannot request live-only entropy through this API. [Random API](../std/rand.tr) · [Runtime dispatch](../crates/trout-runtime/src/services.rs) · [Target support](spec-v0.3.md#runtime-capabilities) |
| Connections | `net::connect` and `accept` yield pool-owned TCP streams. The runtime parses a numeric IP and port. It supports live TCP/UDP on native targets and virtual sockets in simulation. | No TLS client or server handshake, certificate trust store, peer-name verification, or encrypted stream. The public clock measures elapsed time. Certificate validity also needs a trusted date and time. [Network API](../std/net.tr) · [Address parsing](../crates/trout-runtime/src/network.rs) · [Clock service](../crates/trout-runtime/src/services.rs) |
| Post-quantum crypto | The runtime has no post-quantum provider dependency. | Applications lack hybrid TLS key establishment and post-quantum signing or verification. [Runtime dependencies](../crates/trout-runtime/Cargo.toml) · [Lockfile](../Cargo.lock) |

The **package registry** fetches HTTPS files through the system `curl` with a TLS 1.2 minimum. It uses Ed25519 threshold signatures for registry metadata and verifies Sigstore signing certificates and P-256/P-384 ECDSA signatures for releases. The **proof kernel** has a separate incremental Rust SHA-256 implementation for locks and proof-cache identities. These are toolchain-internal facilities. [HTTPS transport](../crates/trout-registry/src/transport.rs) · [Registry signatures](../crates/trout-registry/src/sig.rs) · [Sigstore verifier](../crates/trout-registry/src/sigstore.rs) · [Kernel digest](../crates/trout-kernel/src/sha256.rs)

## Roadmap from the baseline audit

1. **Make live key generation explicit.** Put a maintained provider in the native runtime and keep the proof kernel zero-dependency and unsafe-free. A request for production key material should return an error when OS entropy is unavailable or the program is running in simulation. Use explicit fixtures for replay. Give private keys opaque handles, define when the runtime erases them, and keep key material out of traces. Account for the provider's own entropy, time, network, and allocation through Trout's existing effects. Loading trust material from a file also needs `FS`. A Trout-level `trusted extern "C"` binding requires manifest trust and `! FFI`. [Frozen language specification](spec-v0.1.md) · [Effect checker](../crates/trout-check/src/system_effects.rs)

   The existing `core::rand_fill` path shows where a new host operation needs wiring. The checker assigns its effect, MIR lowers the buffer operation, and the runtime dispatches it to the service. Preserve the existing numeric operation IDs when extending the ABI. [MIR lowering](../crates/trout-mir/src/lower/standard_io.rs) · [Runtime operations](../crates/trout-runtime/src/standard_io.rs)

2. **Ship authenticated native TLS 1.3.** Integrate rustls over a pool-owned `TcpStream`. Take the expected server identity independently from the transport address. Use it for certificate verification and, for a DNS name, SNI. Use platform roots by default, allow explicit application roots, and supply a trusted wall clock. Drive partial reads and writes under one handshake deadline. Return a TLS stream only after authentication and make it the sole owner of the socket. Trout's checker recognizes a fixed list of linear handles. Extend it and pool cleanup to cover failure, timeout, cancellation, and close. Follow the client with server-side accept using an explicit certificate chain and private key. [TLS 1.3](https://www.rfc-editor.org/rfc/rfc8446) · [Linear handle checker](../crates/trout-check/src/linear.rs) · [Runtime cleanup](../crates/trout-runtime/src/standard_io.rs)

   Before release, exchange binary data with an independent TLS peer on loopback through both native backends. Use a fixture CA, DNS identity, and known verification time. Check a valid chain, an unknown CA, a wrong name, and an expired certificate. Check handle cleanup after a cancelled handshake and correct delivery across partial transfers.

3. **Expose application crypto.** Start with HMAC-SHA-256 generation and verification, HKDF-SHA-256, and authenticated encryption such as AES-GCM or ChaCha20-Poly1305. Let the provider verify tags, define how the API ensures unique nonces per key, and release decrypted data only after authentication. Add streaming SHA-256 for large inputs and Ed25519 for application signatures. Exercise published vectors, arbitrary binary data, changed tags, pool exhaustion, and key disposal through the public API. This work can ship independently of TLS. [Existing digest vectors and pool checks](../crates/trout-cli/tests/std_cli_encoding_hash.rs)

4. **Add hybrid TLS as the first post-quantum feature.** Offer `X25519MLKEM768`, which combines X25519 and ML-KEM-768 for session key establishment. Expose the negotiated group and a policy that can require hybrid exchange. Repeat the provider checks below through the Trout API. The certificate chain still determines how the peer authenticates. Treat ML-DSA application signatures as a separate feature with their own key formats and verification vectors. [rustls provider groups](https://github.com/rustls/rustls/blob/v/0.23.49/rustls/src/crypto/aws_lc_rs/mod.rs) · [FIPS 203, ML-KEM](https://csrc.nist.gov/pubs/fips/203/final) · [FIPS 204, ML-DSA](https://csrc.nist.gov/pubs/fips/204/final)

Live TLS on Wasm needs a host-backed transport and entropy contract for the target. Keep native, WASI, freestanding, and simulated support explicit in the public API and conformance tests. [Target capability matrix](spec-v0.3.md#runtime-capabilities)

## Baseline verification on x86-64 Linux

- The checkout's CLI imported `std::hash`, `std::rand`, and `std::net`. It reported `E0150` (unresolved standard module) for `std::tls` and `std::crypto`. Each native backend successfully filled a 32-byte buffer from live entropy.
- The four published SHA-256 vectors matched on MIR, Cranelift, and LLVM. All five embedded tests from `std/hash.tr`, `std/rand.tr`, and `std/net.tr` passed on each native backend at seed 73. Strict verification discharged 68 obligations in those modules and their imports. The two public SHA-256 entry points generated zero obligations. Their digest outputs are checked by the vector tests. [Digest tests](../crates/trout-cli/tests/std_cli_encoding_hash.rs) · [Network and replay tests](../crates/trout-cli/tests/std_net_testing.rs)
- The kernel and runtime unit suites passed (9 and 23 tests), as did the three CLI suites below (10 tests). The registry interoperability and real Sigstore fixture suites passed (33 tests). Wasm capability findings come from the target-specific runtime paths and the published capability matrix. [Registry interop](../crates/trout-registry/tests/interop.rs) · [Sigstore fixture](../crates/trout-registry/tests/real_sigstore.rs)

```sh
cargo test --locked -p trout-kernel -p trout-runtime --lib
cargo test --locked -p trout-cli --test std_cli_encoding_hash --test std_net_testing --test reactor
cargo test --locked -p trout-registry --test interop --test real_sigstore
cargo run --locked -p trout-cli -- verify --strict --json std/hash.tr std/rand.tr std/net.tr
for backend in cranelift llvm; do
    cargo run --locked -p trout-cli -- test --backend "$backend" --seed 73 std/hash.tr std/rand.tr std/net.tr
done
```

### Post-quantum provider trial

A standalone rustls 0.23.49 client using `aws-lc-rs` 1.20.0 connected to an OpenSSL 3.5.7 server on loopback. The client trusted a local fixture CA, requested TLS 1.3, and verified a P-256 certificate for `localhost`. This trial preceded the Trout integration.

| Client policy | Server group | Result |
| --- | --- | --- |
| Provider defaults | `X25519MLKEM768` | Negotiated the hybrid group and received an HTTP 200 response. |
| Provider defaults | `X25519` | Negotiated classical X25519 and received an HTTP 200 response. |
| Require hybrid | `X25519` | Handshake failed because the peers had no shared group. |
| Provider defaults, request a different DNS name | `X25519MLKEM768` | Certificate name verification rejected the connection. |
