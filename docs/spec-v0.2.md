# Trout language specification v0.2 (additive draft)

The v0.1 specification remains the base language. This draft defines the representation and behavior that verified standard-library modules can rely on for Linux x86_64 and macOS ARM64. Existing source-level pool, effect, and contract rules continue to apply. Native objects containing byte operations must be rebuilt together with their runtime.

## Modules and packages

For the breaking alpha revision to file ownership and import resolution, see [File-based modules and declaration identity](spec-module-namespaces.md).

A path beginning with `std::` names a module under the toolchain's `std/` directory. Each path segment is a Trout identifier. For example, `std::collections::vec` resolves to `std/collections/vec.tr`. The compiler resolves this reserved namespace from the selected toolchain. A dependency or a file in the working directory cannot shadow it. Package-local paths resolve from the package's manifest directory. The toolchain version and resolved module contents participate in cache and spec-lock identity.

The package-manager phase implements the following manifest and lock contract.

- The root `[workspace]` declares member package directories relative to its manifest. Members share one resolution and one `trout.lock`. Each canonical package directory has one identity.
- `[dependencies]` maps a local name to a package, version requirement, and source. Path sources resolve relative to the declaring manifest. Git sources lock a full commit. Go-style minimal version selection chooses the highest minimum version required for each package identity.
- A dependency starts with pure computation and allocation in an explicitly supplied region. Additional effects require an explicit root `allow_effects` grant. Grants cannot widen transitively. Trusted C declarations and `@unverified` code require separate root `[trust]` approval. Package resolution executes no arbitrary build scripts.
- The canonical lock records package identities, selected versions and revisions, source-tree SHA-256 hashes, verified spec closure hashes, dependency edges, and granted capabilities in deterministic order. A locked build diagnoses missing or mismatched entries. The independently approved `trout.lock.spec` retains its contract and trust baseline.
- The lock format is version 2 from Trout v0.3. A reader accepts versions 1 and 2 and refuses a higher version; a writer always produces 2. A registry package entry has `source = "registry+<registry id>"` and the SHA-256 digests of its signed release record (`record_sha256`) and archive (`archive_sha256`), and the lock hash covers both. Path and git entries are unchanged from version 1. A version-only dependency, or one with `registry = "trout:public"`, resolves from the `trout:public` registry, the only registry id v0.3 accepts. [registry-v0.3.md §10](registry-v0.3.md#10-consuming-packages) specifies registry resolution and acceptance.
- Sync effect variables `[!E]` range over synchronous effects. An instantiation containing `Async` is ill-formed. Async higher-order functions retain explicit task scopes and budgets through v0.2.

## Strings, bytes and indexing

`Str @p` is an immutable, well-formed UTF-8 view. `Bytes @p` stores arbitrary octets. Both use a data pointer followed by a 64-bit byte count. Data has alignment one and byte stride one. Length, indexing and equality operate on octets. An embedded zero is data. A literal has static storage duration. Native byte output writes exactly the slice length.

`Bytes::from_str(mut p, s)` copies into writable storage. `Str::from_bytes(mut p, b)` validates the entire input before copying into the destination region. Invalid encodings, including overlong sequences, isolated continuation bytes, surrogates and truncated sequences, return `Err(Utf8Error::InvalidUtf8)` and leave the cursor unchanged. Insufficient space returns `Err(Utf8Error::PoolFull)` with the same cursor guarantee. A successful string retains its value if the source bytes are later changed.

A `u8` slice of length `n` costs `n + POOL_SLICE_OVERHEAD` bytes under the v0.1 layout formula. Negative or unrepresentable allocation sizes fail before the cursor moves. Every indexed read or write requires `0 <= i && i < len`. Native code must check this condition wherever it has no proof. The mutable APIs accept only writable storage.

## Pool ownership and layout

`ArenaPool[T]`, `SlotPool[T]`, and `SlicePool[T]` materialize the concrete element layout when instantiated. `Pool::fixed[T](cap)` uses a constant capacity. A declared pool type can supply the element type. Existing unparameterized fixed constructors default to `i64`. Insertion and retrieval copy the complete value, including aggregate fields.

- Arena insertion returns a key identifying its pool and element position. Access through a detached key checks both. Reset starts a new identity. The v0.1 unparameterized arena retains its binding-local numeric indices.
- Slot handles carry the instance identity, index, and generation. Removing a value invalidates that handle. A free list supports constant-time reuse. Removing a slot at generation `u32::MAX` permanently retires it. Capacity accounting excludes retired slots.
- Slice pools append contiguously. A span identifies its pool, offset, and count. A mark identifies its pool and cursor position. Rolling back a mark from the same pool restores the earlier cursor. Storage above the restored cursor is invalidated. Cross-instance or forward marks cannot extend a pool.
- On both native targets, `StackPool::virtual(cap)` and fallible `StackPool::try_reserve(cap)` or typed `Pool::try_reserve[T](cap)` require `! Mem`. Reservation uses page-rounded private anonymous storage with inaccessible guard pages around the accessible mapping. Logical capacity remains the requested capacity. Failed fallible reservations return `Err(PoolFull)`. A scoped virtual root that cannot be created traps before its body uses any storage. The owner releases mappings on scope exit, including early returns.
- `SharedPool` hands out disjoint chunks. A successful `try_chunk(bytes)` atomically advances the shared cursor and returns a child stack pool (`SharedChunk`) with an exclusive byte range. Passing the chunk to another function preserves its allocation cursor. Failure leaves the cursor unchanged. A child allocates without synchronization inside its chunk. Simulation orders handoffs in scheduler order. A handoff does not transfer ownership of the backing mapping. Children and views must finish before the owner releases it.

## Verification conditions

At a loop, establish each `inv` on entry. At an arbitrary iteration head, forget modified values, assume the invariants and the loop guard, then prove that every back edge preserves the invariants. Exiting through a false guard can use its negation. A `break` carries the facts from that exit. An explicit `return` establishes the function postconditions on its own path.

A `dec` expression denotes a nonnegative integer at an iteration head where the guard is true. Every back edge, including `continue`, must strictly decrease it. For a half-open `lo..hi` range, evaluate the endpoints once and infer the metric `hi - i`. An empty range executes zero iterations.

A bounded universal proposition ranges over integer indices `lo <= i && i < hi`. A premise may be instantiated at an index only within that range. To prove a universal goal, choose a fresh arbitrary index in the range and prove the body, including its indexing bounds. An empty range satisfies the universal. A write invalidates facts about the previous contents unless preservation is proved.

Specialize generic function and method contracts at their call's actual arguments, receiver and types. The caller establishes the specialized preconditions. Only checked definitions and proof obligations may justify the result. Unsupported theories and exhausted proof budgets produce `unknown`. The independent, dependency-free v0.1 proof kernel checks the certificates for discharged arithmetic obligations.
