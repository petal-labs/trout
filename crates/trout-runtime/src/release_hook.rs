//! Late-bound handle release for pool teardown.
//!
//! Pool teardown must release any I/O handles that live inside the pool's memory, but a
//! program that never touches host I/O must not link the I/O runtime just to do so. This
//! module therefore holds only a function pointer and never names the I/O table; the table
//! installs its release function the first time it is reached, so every handle is created
//! after registration.

use std::sync::OnceLock;

static RELEASE: OnceLock<fn(usize, usize)> = OnceLock::new();

pub use registration::register;

// `register` is its own module so that rustc gives it a separate codegen unit. It is the
// only user of `OnceLock::set`, and an ELF linker extracts whole archive members, so a
// unit shared with `release` would drag the instantiated `OnceLock` initializer, and
// everything that unit references, into every program that tears down a pool. This
// module, too, must keep a codegen unit of its own, so the runtime profile's
// `codegen-units` for trout-runtime (root `Cargo.toml`) stays high enough that rustc
// never merges units.
mod registration {
    /// Installs the release function. The first call wins; later calls are no-ops.
    pub fn register(release: fn(usize, usize)) {
        if super::RELEASE.get().is_none() {
            let _ = super::RELEASE.set(release);
        }
    }
}

/// Releases every handle owned by `[base, base + extent)`, or does nothing when no release
/// function has been registered (no handle can exist then).
pub fn release(base: usize, extent: usize) {
    if let Some(release) = RELEASE.get() {
        release(base, extent);
    }
}
