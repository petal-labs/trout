//! Signed sparse HTTPS registry protocol for Trout packages (protocol v1).
//!
//! Package identity is `registry_id` + canonical name and never includes a storage URL.
//! Mutable metadata (bootstrap, version lists, yanks) is signed by Ed25519 index keys;
//! immutable release records are signed with Sigstore by an authorized publisher
//! workflow; the root controls keys, publisher authorizations and revocations.
//! See `docs/registry-v0.3.md`.

#![forbid(unsafe_code)]

pub mod admin;
pub mod archive;
pub mod client;
pub mod consume;
pub mod encoding;
pub mod error;
pub mod feed;
pub mod intake;
pub mod json;
mod lock;
pub mod model;
pub mod name;
pub mod publish;
pub mod root;
pub mod sig;
pub mod sigstore;
pub mod state;
pub mod summary;
pub mod transport;

#[cfg(feature = "testkit")]
pub mod testkit;

pub use error::{ErrorKind, RegistryError, Result};
