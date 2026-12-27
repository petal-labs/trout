# Security Policy

## Supported Versions

Security fixes are applied to `main` and backported to the latest minor release series when feasible.

| Version | Supported |
| --- | --- |
| `main` (`0.3.0-dev`) | Yes |
| `0.2.x` | Yes |
| `< 0.2.0` | No |

## Reporting a Vulnerability

**Please do not report security vulnerabilities through public GitHub issues, pull requests, or discussions.**

Report vulnerabilities privately using [GitHub Security Advisories](https://github.com/petal-labs/trout/security/advisories/new).

Include as much of the following as you can:

- Affected Trout version or commit SHA, host OS/architecture, and backend (`cranelift`, `llvm`, or `wasm`).
- A minimal reproduction (`.tr` source, `trout.toml`, archive/fixture, or exact CLI command).
- Expected vs. actual behavior and an assessment of the security impact.
- Any suggested fix or mitigation, if you have one.

## Scope

We treat issues affecting the following trust boundaries as high priority:

- **Proof-checking kernel (`crates/trout-kernel`):** Soundness bugs that accept an invalid or hole-containing Alethe proof, or produce a false `proven` verdict.
- **Capability, effect, and trust enforcement (`crates/trout-check`, `crates/trout-cli`):** Bypasses that let a dependency exercise ungranted ambient effects, invoke FFI or `@unverified` code without root `[trust]` approval, silently widen capabilities, or bypass `trout.lock.spec` integrity checks.
- **Toolchain digests (`crates/trout-core`):** Defects in the SHA-256 used for lock, registry, and proof-cache identities that let a wrong digest be accepted or two distinct inputs share an identity.
- **Signed package registry (`crates/trout-registry`):** Signature, Sigstore/Rekor, or root-chain verification bypasses; rollback/equivocation acceptance; path traversal or unsafe archive extraction.
- **Runtime, TLS, and cryptography (`crates/trout-runtime`, `crates/trout-rt-abi`):** Memory safety violations, FFI boundary guard bypasses, TLS 1.3 / SPIFFE authorization flaws, or cryptographic primitive defects.
- **Toolchain & editor servers (`trout-cli`, `trout-lsp`):** Arbitrary code execution, command injection, or unintended file access when checking, verifying, formatting, or inspecting untrusted source files or manifests.

For malicious or compromised packages published to the `trout:public` index (rather than bugs in the Trout toolchain itself), see the takedown and revocation policy in [`petal-labs/trout-index`](https://github.com/petal-labs/trout-index/blob/main/POLICY.md).

## Response and Disclosure

- We aim to acknowledge new reports within **3 business days** and provide an initial triage assessment within **7 business days**.
- We coordinate disclosure with reporters so a fix or mitigation is available before public details are released, and we credit reporters in release notes and advisories unless they prefer to remain anonymous.
