//! Registry-agnostic seam the resolver uses to serve registry dependencies.
//!
//! `trout-check` cannot depend on `trout-registry`, so the resolver talks to a registry only
//! through [`RegistryBackend`]. The backend authenticates versions and release records and
//! hands back integrity-verified source directories; MVS, policy and checking stay here.

use crate::manifest::ManifestError;
use crate::pkg::mvs::RegistryPin;
use crate::pkg::semver::{SemVer, VersionReq};
use std::path::PathBuf;

/// One published version of a registry package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryVersion {
    pub version: SemVer,
    /// Yanked versions are never newly selected, but an existing lock on one keeps working.
    pub yanked: bool,
}

/// The authenticated release record of one registry package version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryRelease {
    pub pin: RegistryPin,
    /// Same-registry dependency edges, taken from the signed record.
    pub deps: Vec<(String, VersionReq)>,
    /// The record's `source_tree_hash`: the source-tree hash of the extracted archive. A
    /// vendored copy of the release must have it.
    pub source_tree_hash: String,
    /// Record claims, for review and the early policy check.
    pub declared: DeclaredSurface,
}

/// What a release record declares about its package. Local checking stays authoritative.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeclaredSurface {
    pub effects: Vec<String>,
    pub ffi: Vec<String>,
    pub unverified: Vec<String>,
    /// Publisher claim, display only.
    pub proof_obligations: u64,
    /// Publisher claim, display only.
    pub proof_proved: u64,
}

/// A source of registry packages. Revocation is reported as an error from `versions` or
/// `release`; the resolver propagates it and never filters it out.
pub trait RegistryBackend: Send + Sync {
    /// Lists every published version of `name`, with its yank state.
    fn versions(
        &self,
        registry_id: &str,
        name: &str,
    ) -> Result<Vec<RegistryVersion>, ManifestError>;

    /// Loads and authenticates the release record of `name` `version`. With `locked`, the
    /// record must match those digests.
    fn release(
        &self,
        registry_id: &str,
        name: &str,
        version: &SemVer,
        locked: Option<&RegistryPin>,
    ) -> Result<RegistryRelease, ManifestError>;

    /// Returns the integrity-verified source directory of a selected release.
    fn materialize(
        &self,
        name: &str,
        version: &SemVer,
        pin: &RegistryPin,
    ) -> Result<PathBuf, ManifestError>;
}
