//! Capability-gated, deterministic package management (`trout.toml` + `trout.lock`).

pub mod atomic;
pub mod bind;
pub mod edit;
pub mod lockfile;
pub mod mvs;
pub mod registry;
pub mod semver;
pub mod source;
pub mod workspace;

pub use atomic::write_atomic;
pub use bind::{display_pkg_symbol, qualified_pkg_symbol};
pub use edit::{
    format_dep_entry, grant_capabilities_in_toml, grant_trust_in_toml, remove_dependency_from_toml,
    upsert_dependency_in_toml,
};
pub use lockfile::{LOCKFILE_RESOLVER, LOCKFILE_VERSION, LockedPackage, Lockfile};
pub use mvs::{MvsMode, MvsResolution, RegistryPin};
pub use registry::{DeclaredSurface, RegistryBackend, RegistryRelease, RegistryVersion};
pub use semver::{SemVer, VersionReq, VersionReqKind};
pub use source::{
    FORBIDDEN_BUILD_SCRIPTS, GitCache, compute_proof_bundle_hash, compute_tree_merkle_hash,
    copy_package_tree, global_cache_dir, validate_no_build_scripts,
};
pub use workspace::{
    CapabilityWideningViolation, DependencyPolicy, PackagePolicy, PlannedPackage, ResolveOptions,
    ResolvedPackage, ResolvedWorkspace, VendorResult, VendorStage, VendoredPackage, WorkspacePlan,
    compute_package_spec_closure, find_enclosing_workspace, locate_workspace, plan_workspace,
    resolve_workspace, vendor_workspace,
};
