# Capability-Gated Packages & Workspaces

Trout's package manager (`trout add`, `remove`, `update`, `fetch`, `vendor`, `trout.toml`, `trout.lock`) is designed around supply-chain safety and reproducibility:

- **Zero build scripts (`E0163`):** Packages cannot execute arbitrary install or compile-time scripts.
- **Deterministic Minimal Version Selection (MVS):** `trout fetch` selects the highest minimum compatible SemVer pin without silently jumping to newer major/minor versions unless you explicitly run `trout update`.
- **Default-deny ambient capabilities (`E0317`):** Dependencies are pure (`+ Alloc`) by default. Any ambient effect (`Net`, `FS`, `IO`, `Env`, `Clock`, `Rand`, `Mem`, `Async`, `FFI`) requires an explicit grant in the root `trout.toml` via `allow_effects = [...]` or `[capabilities]`.
- **Transitive FFI & `@unverified` quarantine (`L0102`):** Any dependency using `trusted extern "C"`, `[ffi.<name>]`, or `@unverified` requires explicit root `[trust]` approval, surfaced in `trout query trust-audit` and locked in `trout.lock.spec`.
- **Optional proof files.** A package can include [Alethe proofs](./formal-verification.md#share-a-proof-with-a-package) in `proofs/`. When you verify a dependency, Trout checks each proof locally and rejects files that are invalid or out of date.

## Example `trout.toml`

```toml
[package]
name = "service_app"
version = "0.2.0"
entry = "src/main.tr"

[dependencies]
json_helpers = { path = "../json_helpers" }
http_client = { git = "https://example.com/petal-labs/http.git", rev = "0123456789abcdef0123456789abcdef01234567", allow_effects = ["Net", "Async", "Clock"] }

[verify]
rlimit = 200000
strict = true

[trust]
modules = []
packages = []
```

## Common Package Workflows

```bash
# Add a local path or commit-pinned git dependency
trout add helpers --path ../helpers
trout add netkit --git https://example.com/netkit.git --rev <40-char-sha> --allow-effect Net

# Lock, fetch, and vendor for 100% offline reproducible builds
trout fetch --locked
trout vendor -o vendor/
trout verify --offline --locked --manifest trout.toml
```
