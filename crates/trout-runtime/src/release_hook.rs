//! Late-bound handle release for pool teardown.
//!
//! Pool teardown must release any I/O handles that live inside the pool's memory, but a
//! program that never touches host I/O must not link the I/O runtime just to do so. This
//! module therefore holds only a function pointer and never names the I/O table; the table
//! installs its release function the first time it is reached, so every handle is created
//! after registration.

use std::sync::OnceLock;

static RELEASE: OnceLock<fn(usize, usize)> = OnceLock::new();

/// Installs the release function. The first call wins; later calls are no-ops.
pub fn register(release: fn(usize, usize)) {
    if RELEASE.get().is_none() {
        let _ = RELEASE.set(release);
    }
}

/// Releases every handle owned by `[base, base + extent)`, or does nothing when no release
/// function has been registered (no handle can exist then).
pub fn release(base: usize, extent: usize) {
    if let Some(release) = RELEASE.get() {
        release(base, extent);
    }
}
