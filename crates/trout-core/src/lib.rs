//! Shared zero-dependency primitives: SHA-256 hashing and a minimal JSON value.

pub mod json;
pub mod sha256;

pub use json::JsonVal;
pub use sha256::{Sha256, sha256_hex, sha256_prefixed};
