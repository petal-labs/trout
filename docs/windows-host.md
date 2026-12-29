# Windows x64 MSVC runtime host services

This matrix covers operations dispatched by `trout-runtime` on
`x86_64-pc-windows-msvc`. The native ABI, compiler object writer, linker and
network parity have their own gates under #244. The runtime keeps the same
operation numbers, signatures, effect checks and pool ownership.

| Area | Windows behavior |
| --- | --- |
| Paths and directories | Host calls accept UTF-8, converting via Rust paths to UTF-16. Directory cycle detection follows the final link and uses the opened volume serial and file index. The portable `std::path` lexical API retains slash separators. |
| Files | Read, write, create-new, append and truncate use the native open options. Positional I/O saves and restores the sequential cursor. File sync flushes the handle. A read-only map is an anonymous, budgeted snapshot and requires a readable handle even for empty files. |
| Sharing and locks | Shared and exclusive file locks use Windows byte-range locking. A conflicting try-lock returns false. Sharing and lock violations (32, 33) become `WouldBlock`. Access denied becomes `PermissionDenied`. Windows can enforce locks against other readers and writers. |
| Metadata and links | The read-only attribute is reported directly. Mode is zero because POSIX permission bits are unavailable. Link creation infers directory links from existing targets, otherwise creates file links. Missing symlink privilege yields `PermissionDenied`. |
| Temporary files | Create exclusively in the selected directory, inheriting its ACL. Use a private directory for private data. Cleanup checks the original handle identity against the name without following a replacement link. Persist flushes the file and renames on the same volume without a delete-first window. Read-only destinations fail with `PermissionDenied`. Reparse-point destinations and cross-volume installs return `Unsupported`. No Unix directory-fsync durability guarantee applies. As on Unix, callers must control the directory against concurrent name substitution. |
| Processes | Launch a native executable with discrete arguments using Rust Command. Batch files with .cmd or .bat extensions return `Unsupported`. Environment edits are private to Trout, match ASCII names case-insensitively and are applied to child commands. Temporary and home directory lookup use Windows variables. |
| Capture and deadlines | Two scoped readers drain binary stdout and stderr into a bounded queue and the caller's byte budget. Overflow returns `OutOfMemory` after terminating and reaping the child. Capture waits for EOF. For deadlines use spawn, try_wait against the monotonic clock, kill and wait. Closing a live child handle terminates and waits for that child. Descendant process trees have no job-object guarantee. |
| Exit and signals | Trout exit codes retain their portable 0–255 range. Wait widens the unsigned Windows status to i64 so high-bit exception statuses stay distinct from host errors. Kill terminates the process. Unix signal listen and wait return `Unsupported`. |
| Time, entropy and simulation | Real time and monotonic time use SystemTime and Instant. Secure bytes use getrandom. Seeded tables use virtual files, virtual time and the seeded byte stream. Process and environment edits return `Unsupported` in simulation. Secure random fails and zeroes the buffer. |

## Reproduce

Use stable x64 MSVC Rust with Visual Studio C++ tools, Windows SDK, CMake and
NASM on PATH. A native job runs the following in PowerShell.

```powershell
$env:TROUT_HOST_MEASURE = '1'
cargo test --locked -p trout-runtime
cargo run --locked -p trout-mir --example host_std
cargo clippy --locked -p trout-runtime --all-targets -- -D warnings
```

The standalone native test launches its own executable as a child on Windows,
Linux and macOS. It checks binary output byte-for-byte and shared error codes.
The MIR runner discovers the unit and simulation tests in fs, path, io, env,
process, time and rand. The process module's host calls are exercised directly
by the native test. The measurement flag adds repeated I/O and process trials
plus process handle and peak memory samples on Windows and Linux. Hosted
timings are diagnostic only. Use the controlled benchmark policy in #244 for
regression decisions.
