//! Multi-package `[workspace]` & dependency graph resolver backed by Go-style MVS,
//! `trout.lock` verification, `vendor/` offline support, and root capability/trust policy.

use crate::lock::{VerifierPolicy, compute_spec_lock};
use crate::manifest::{
    DependencySource, DependencySpec, FfiLibDescriptor, ManifestError, ResolvedProject,
    TroutManifest, manifest_dir, visit_local_module,
};
use crate::pkg::atomic::write_atomic;
use crate::pkg::bind::{BoundUnit, link_packages};
use crate::pkg::lockfile::{LockedPackage, Lockfile};
use crate::pkg::mvs::{
    CandidateRelease, MvsEdge, MvsMode, MvsResolution, PackageProvider, PinKind, RegistryPin,
    no_registry, resolve_mvs,
};
use crate::pkg::registry::{DeclaredSurface, RegistryBackend, RegistryVersion};
use crate::pkg::semver::{SemVer, VersionReq};
use crate::pkg::source::{
    GitCache, compute_tree_merkle_hash, compute_tree_merkle_hash_with_manifest, copy_package_tree,
    global_cache_dir, validate_no_build_scripts,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use trout_core::Sha256;
use trout_syntax::ast::{ImplMemberKind, SourceFile, TopItem, TopItemKind};
use trout_syntax::{format_file, parse_source};

#[derive(Clone)]
pub struct ResolveOptions {
    pub offline: bool,
    pub locked: bool,
    pub include_dev_deps: bool,
    pub cache_dir: Option<PathBuf>,
    pub mode: MvsMode,
    pub upgrade_targets: BTreeSet<String>,
    pub force_fetch: bool,
    /// Writes `trout.lock` (by atomic replace) at the end of a successful resolution.
    pub write_lock: bool,
    /// Resolves for a new lock without writing it: the existing lock still pins releases
    /// for selection, but the result is not required to match it. The caller writes
    /// `ResolvedWorkspace::lockfile` once its own checks pass.
    pub relock: bool,
    /// Replaces one `trout.toml` with this text for the resolution: `(canonical path,
    /// text)`. Lets a pending manifest edit be resolved before it is written.
    pub manifest_override: Option<(PathBuf, String)>,
    pub target_package: Option<String>,
    /// Serves registry dependencies; without one they resolve only from `vendor/`.
    pub registry: Option<Arc<dyn RegistryBackend>>,
    /// Registry selections kept as if a lock entry pinned them, for packages the lock (if
    /// any) has no registry entry for: name to version and digests. Loading a registry
    /// package inside its root workspace's resolution passes the root's selections here,
    /// so the nested resolve reuses exactly those releases and needs no version lists.
    pub registry_pins: BTreeMap<String, (SemVer, RegistryPin)>,
    /// Materializes the source of every selected registry release (default). Without it,
    /// the resolver runs MVS and loads only the release records of selected versions, so
    /// no archive is fetched: [`plan_workspace`] reports that selection. [`resolve_workspace`]
    /// needs the sources and refuses `false`.
    pub registry_materialize: bool,
}

impl std::fmt::Debug for ResolveOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolveOptions")
            .field("offline", &self.offline)
            .field("locked", &self.locked)
            .field("include_dev_deps", &self.include_dev_deps)
            .field("cache_dir", &self.cache_dir)
            .field("mode", &self.mode)
            .field("upgrade_targets", &self.upgrade_targets)
            .field("force_fetch", &self.force_fetch)
            .field("write_lock", &self.write_lock)
            .field("relock", &self.relock)
            .field(
                "manifest_override",
                &self.manifest_override.as_ref().map(|(p, _)| p),
            )
            .field("target_package", &self.target_package)
            .field(
                "registry",
                &self.registry.as_ref().map(|_| "RegistryBackend"),
            )
            .field("registry_pins", &self.registry_pins)
            .field("registry_materialize", &self.registry_materialize)
            .finish()
    }
}

impl Default for ResolveOptions {
    fn default() -> Self {
        Self {
            offline: false,
            locked: false,
            include_dev_deps: false,
            cache_dir: None,
            mode: MvsMode::Minimal,
            upgrade_targets: BTreeSet::new(),
            force_fetch: false,
            write_lock: false,
            relock: false,
            manifest_override: None,
            target_package: None,
            registry: None,
            registry_pins: BTreeMap::new(),
            registry_materialize: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DependencyPolicy {
    pub package: String,
    pub is_dependency: bool,
    pub allow_effects: BTreeSet<String>,
    pub trusted_ffi: bool,
    pub trusted_unverified: bool,
    pub ffi_libs: Vec<FfiLibDescriptor>,
    /// Package directory, the base of relative FFI archive paths.
    pub dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityWideningViolation {
    pub requester: String,
    pub target: String,
    pub effect: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackagePolicy {
    // Fast-path standalone projects do not qualify their source units by package.
    standalone_process: bool,
    pub packages: BTreeMap<String, DependencyPolicy>,
    pub widening_violations: Vec<CapabilityWideningViolation>,
    pub root_trust_packages: BTreeSet<String>,
    pub root_trust_unverified: BTreeSet<String>,
    pub root_trust_ffi: BTreeSet<String>,
    pub root_trust_modules: Vec<String>,
}

impl PackagePolicy {
    pub fn from_standalone_manifest(m: &TroutManifest, dir: &Path) -> Self {
        let mut policy = Self {
            standalone_process: m
                .capabilities
                .get(&m.package_name)
                .is_some_and(|e| e.iter().any(|name| name == "Process")),
            root_trust_packages: m.trust_packages.iter().cloned().collect(),
            root_trust_unverified: m.trust_unverified.iter().cloned().collect(),
            root_trust_ffi: m.trust_ffi.iter().cloned().collect(),
            root_trust_modules: m.trust_modules.clone(),
            ..Self::default()
        };
        if !m.ffi_libs.is_empty() {
            let trusted_ffi = !m.trust_modules.is_empty()
                || policy.root_trust_packages.contains(&m.package_name)
                || policy.root_trust_ffi.contains(&m.package_name);
            policy.packages.insert(
                m.package_name.clone(),
                DependencyPolicy {
                    package: m.package_name.clone(),
                    is_dependency: false,
                    allow_effects: BTreeSet::new(),
                    trusted_ffi,
                    trusted_unverified: true,
                    ffi_libs: m.ffi_libs.values().cloned().collect(),
                    dir: dir.to_path_buf(),
                },
            );
        }
        policy
    }

    pub(crate) fn allows_process(&self, package: Option<&str>) -> bool {
        package.map_or(self.standalone_process, |name| {
            self.packages
                .get(name)
                .is_some_and(|pkg| pkg.allow_effects.contains("Process"))
        })
    }

    pub fn is_empty(&self) -> bool {
        !self.standalone_process && self.packages.is_empty() && self.widening_violations.is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedPackage {
    pub name: String,
    pub version: SemVer,
    pub root_dir: PathBuf,
    pub manifest: TroutManifest,
    pub is_workspace_member: bool,
    pub source_label: String,
    pub rel_path: Option<String>,
    pub rev: Option<String>,
    pub tag: Option<String>,
    pub source_hash: String,
    pub spec_closure_hash: String,
    pub allow_effects: Vec<String>,
    pub trusted: bool,
    pub dep_aliases: BTreeMap<String, String>,
    pub dependencies: Vec<String>,
    /// Registry digests, for registry packages only.
    pub registry: Option<RegistryPin>,
    /// Release-record claims, for registry packages only.
    pub declared: Option<DeclaredSurface>,
}

#[derive(Debug, Clone)]
pub struct ResolvedWorkspace {
    pub root_dir: PathBuf,
    pub root_manifest: TroutManifest,
    pub lockfile: Lockfile,
    pub lockfile_path: PathBuf,
    pub cache_dir: PathBuf,
    pub member_names: Vec<String>,
    pub packages: BTreeMap<String, ResolvedPackage>,
    pub topo_order: Vec<String>,
    pub package_policy: PackagePolicy,
}

impl ResolvedWorkspace {
    /// Builds a `ResolvedProject` compilation unit for one workspace member (or the single root package).
    pub fn project_for_member(&self, member_name: &str) -> Result<ResolvedProject, ManifestError> {
        let member = self
            .packages
            .get(member_name)
            .ok_or_else(|| ManifestError {
                code: "E0150",
                message: format!("unknown workspace member `{member_name}`"),
            })?;
        // Collect reachable dependency packages for this member in topological order
        let mut reachable = BTreeSet::new();
        let mut stack: Vec<String> = member.dep_aliases.values().cloned().collect();
        while let Some(dep) = stack.pop() {
            if !reachable.insert(dep.clone()) {
                continue;
            }
            if let Some(pkg) = self.packages.get(&dep) {
                for next in pkg.dep_aliases.values() {
                    stack.push(next.clone());
                }
            }
        }

        let mut bound_units: Vec<BoundUnit> = Vec::new();
        for name in &self.topo_order {
            if name == member_name || !reachable.contains(name) {
                continue;
            }
            let pkg = &self.packages[name];
            load_package_bound_units(pkg, true, &mut bound_units)?;
        }
        load_package_bound_units(member, false, &mut bound_units)?;

        let linked_pkg = link_packages(bound_units)?;
        let raw_units: Vec<(PathBuf, String, SourceFile)> = linked_pkg
            .into_iter()
            .map(|u| (u.path, u.source, u.ast))
            .collect();
        let linked_all = crate::stdlib::link(raw_units)?;

        // Effective manifest merges member's package/entry with root's verify & trust settings
        let mut eff_manifest = member.manifest.clone();
        eff_manifest.trust_modules = self.root_manifest.trust_modules.clone();
        eff_manifest.trust_packages = self.root_manifest.trust_packages.clone();
        eff_manifest.trust_unverified = self.root_manifest.trust_unverified.clone();
        eff_manifest.trust_ffi = self.root_manifest.trust_ffi.clone();
        if !self.root_manifest.has_package {
            eff_manifest.rlimit = self.root_manifest.rlimit;
            eff_manifest.strict = self.root_manifest.strict;
        }

        Ok(ResolvedProject {
            manifest: eff_manifest,
            root_dir: member.root_dir.clone(),
            workspace_root: self.root_dir.clone(),
            files: linked_all,
            package_policy: self.package_policy.clone(),
            packages: self.packages.clone(),
            lockfile: Some(self.lockfile.clone()),
        })
    }

    /// Returns the default member to target when `--package` is omitted.
    pub fn default_member_name(&self) -> Result<String, ManifestError> {
        if self.member_names.len() == 1 {
            return Ok(self.member_names[0].clone());
        }
        // Prefer a member not depended on by other members (typically the binary root app)
        let depended_on: BTreeSet<&str> = self
            .member_names
            .iter()
            .filter_map(|m| self.packages.get(m))
            .flat_map(|p| p.dep_aliases.values().map(String::as_str))
            .collect();
        let roots: Vec<&String> = self
            .member_names
            .iter()
            .filter(|m| !depended_on.contains(m.as_str()))
            .collect();
        if roots.len() == 1 {
            return Ok(roots[0].clone());
        }
        self.member_names
            .first()
            .cloned()
            .ok_or_else(|| ManifestError {
                code: "E0149",
                message: "workspace declares no members and no `[package]`".to_string(),
            })
    }
}

/// Walks ancestors of `pkg_dir` to find an enclosing `[workspace]` `trout.toml` whose
/// `members` list contains `pkg_dir`.
pub fn find_enclosing_workspace(pkg_dir: &Path) -> Result<Option<PathBuf>, ManifestError> {
    let Ok(canon_pkg) = pkg_dir.canonicalize() else {
        return Ok(None);
    };
    let mut cur = canon_pkg.parent();
    while let Some(dir) = cur {
        let candidate = dir.join("trout.toml");
        if candidate.is_file()
            && let Ok(src) = fs::read_to_string(&candidate)
            && let Ok(manifest) = TroutManifest::parse_toml(&src)
            && let Some(ws) = &manifest.workspace
        {
            for member in &ws.members {
                let member_path = dir.join(member);
                if let Ok(canon_member) = member_path.canonicalize()
                    && canon_member == canon_pkg
                {
                    return Ok(Some(candidate));
                }
            }
        }
        cur = dir.parent();
    }
    Ok(None)
}

/// The text of the manifest at `path`: `opts.manifest_override` when it names `path`,
/// otherwise the file on disk.
fn read_manifest_src(path: &Path, opts: &ResolveOptions) -> std::io::Result<String> {
    manifest_src_with(path, opts.manifest_override.as_ref())
}

fn manifest_src_with(
    path: &Path,
    manifest_override: Option<&(PathBuf, String)>,
) -> std::io::Result<String> {
    match manifest_override {
        Some((over, text)) if over == path => Ok(text.clone()),
        _ => fs::read_to_string(path),
    }
}

/// One package of a [`WorkspacePlan`]: what MVS selected, with the root's grants to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedPackage {
    pub name: String,
    pub version: SemVer,
    pub is_workspace_member: bool,
    /// Registry digests, for registry packages only.
    pub registry: Option<RegistryPin>,
    /// Release-record claims, for registry packages only.
    pub declared: Option<DeclaredSurface>,
    /// The selected packages this package depends on, sorted.
    pub dependencies: Vec<String>,
    /// Effects the root manifest grants this package (`allow_effects`, `[capabilities]`).
    pub granted_effects: BTreeSet<String>,
    /// Whether the root's `[trust]` covers this package's FFI.
    pub trusted_ffi: bool,
    /// Whether the root's `[trust]` covers this package's `@unverified` functions.
    pub trusted_unverified: bool,
}

/// The dependency graph a resolution selects, computed from manifests and release records
/// only: no registry archive is fetched when `registry_materialize` is `false`.
#[derive(Debug, Clone)]
pub struct WorkspacePlan {
    /// The root `trout.toml`, which alone grants effects and trust.
    pub root_manifest_path: PathBuf,
    pub root_manifest: TroutManifest,
    pub member_names: Vec<String>,
    pub packages: BTreeMap<String, PlannedPackage>,
}

/// The selection MVS made for a workspace, and the state the rest of a resolution needs.
struct Selection {
    ws_manifest_path: PathBuf,
    ws_root_dir: PathBuf,
    root_manifest: TroutManifest,
    cache_dir: PathBuf,
    lockfile_path: PathBuf,
    existing_lock: Option<Lockfile>,
    member_dirs: BTreeMap<String, (PathBuf, TroutManifest, String)>,
    member_names: Vec<String>,
    ws_deps: BTreeMap<String, DependencySpec>,
    provider: FsGitProvider,
    mvs: MvsResolution,
}

/// Selects the dependency graph of a workspace and reports it with the root's grants to
/// each package. With `opts.registry_materialize` set to `false`, registry packages are
/// selected from their authenticated release records alone and no archive is fetched.
pub fn plan_workspace(
    manifest_or_dir: &Path,
    opts: &ResolveOptions,
) -> Result<WorkspacePlan, ManifestError> {
    let sel = select_workspace(manifest_or_dir, opts)?;
    let grants = root_grants(&sel.root_manifest, opts.include_dev_deps);
    let mut packages = BTreeMap::new();
    for (name, rel) in &sel.mvs.selected {
        let is_member = sel.member_dirs.contains_key(name);
        let mut dependencies: Vec<String> = rel
            .deps
            .iter()
            .filter(|e| sel.mvs.selected.contains_key(&e.package))
            .map(|e| e.package.clone())
            .collect();
        dependencies.sort();
        dependencies.dedup();
        packages.insert(
            name.clone(),
            PlannedPackage {
                name: name.clone(),
                version: rel.version.clone(),
                is_workspace_member: is_member,
                registry: rel.registry.clone(),
                declared: sel
                    .provider
                    .registry_declared
                    .get(&(name.clone(), rel.version.clone()))
                    .cloned(),
                dependencies,
                granted_effects: package_grants(&grants, name, is_member),
                trusted_ffi: trusted_by_root(&sel.root_manifest, name, false),
                trusted_unverified: trusted_by_root(&sel.root_manifest, name, true),
            },
        );
    }
    Ok(WorkspacePlan {
        root_manifest_path: sel.ws_manifest_path,
        root_manifest: sel.root_manifest,
        member_names: sel.member_names,
        packages,
    })
}

/// Effects the root manifest grants, by package: `allow_effects` of its dependencies
/// (dev-dependencies with `include_dev_deps`) and workspace dependencies, and
/// `[capabilities]`. Only the root manifest can grant.
fn root_grants(
    root_manifest: &TroutManifest,
    include_dev_deps: bool,
) -> BTreeMap<String, BTreeSet<String>> {
    let mut grants: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let dev = include_dev_deps.then_some(&root_manifest.dev_dependencies);
    let ws = root_manifest.workspace.as_ref().map(|w| &w.dependencies);
    for deps in [Some(&root_manifest.dependencies), dev, ws]
        .into_iter()
        .flatten()
    {
        for dep in deps.values() {
            grants
                .entry(dep.target_package_name().to_string())
                .or_default()
                .extend(dep.allow_effects.iter().cloned());
        }
    }
    for (pkg, effs) in &root_manifest.capabilities {
        grants
            .entry(pkg.clone())
            .or_default()
            .extend(effs.iter().cloned());
    }
    grants
}

fn package_grants(
    grants: &BTreeMap<String, BTreeSet<String>>,
    name: &str,
    member: bool,
) -> BTreeSet<String> {
    let mut effects = grants.get(name).cloned().unwrap_or_default();
    if member {
        // Existing ambient capabilities are implicit in workspace members. Process is opt-in.
        effects.retain(|e| e == "Process");
    }
    effects
}

/// Whether the root's `[trust]` covers `pkg_name`'s FFI or (`for_unverified`) its
/// `@unverified` functions.
fn trusted_by_root(root_manifest: &TroutManifest, pkg_name: &str, for_unverified: bool) -> bool {
    let listed = |list: &[String]| list.iter().any(|p| p == pkg_name);
    if listed(&root_manifest.trust_packages) {
        return true;
    }
    if for_unverified && listed(&root_manifest.trust_unverified) {
        return true;
    }
    if !for_unverified && listed(&root_manifest.trust_ffi) {
        return true;
    }
    root_manifest.trust_modules.iter().any(|m| {
        m == pkg_name
            || m.starts_with(&format!("{pkg_name}::"))
            || m.starts_with(&format!("{pkg_name}/"))
    })
}

/// Resolves an entire Trout workspace or standalone package with dependencies.
pub fn resolve_workspace(
    manifest_or_dir: &Path,
    opts: &ResolveOptions,
) -> Result<ResolvedWorkspace, ManifestError> {
    if !opts.registry_materialize {
        return Err(ManifestError {
            code: "E0150",
            message: "internal error: resolving a workspace needs registry sources; use `plan_workspace` without them".to_string(),
        });
    }
    let Selection {
        ws_manifest_path: _,
        ws_root_dir,
        root_manifest,
        cache_dir,
        lockfile_path,
        existing_lock,
        member_dirs,
        member_names,
        ws_deps,
        provider,
        mvs,
    } = select_workspace(manifest_or_dir, opts)?;
    // Root capability grants & trust policy (ONLY root manifest can grant!)
    let root_grants = root_grants(&root_manifest, opts.include_dev_deps);
    let root_trust_packages: BTreeSet<String> =
        root_manifest.trust_packages.iter().cloned().collect();
    let root_trust_unverified: BTreeSet<String> =
        root_manifest.trust_unverified.iter().cloned().collect();
    let root_trust_ffi: BTreeSet<String> = root_manifest.trust_ffi.iter().cloned().collect();
    let root_trust_modules = root_manifest.trust_modules.clone();

    let verifier_policy = root_manifest.verifier_policy();
    let mut resolved_packages: BTreeMap<String, ResolvedPackage> = BTreeMap::new();
    let mut policy_map: BTreeMap<String, DependencyPolicy> = BTreeMap::new();
    let mut widening_violations: Vec<CapabilityWideningViolation> = Vec::new();
    let mut locked_entries: Vec<LockedPackage> = Vec::new();

    for name in &mvs.topo_order {
        let rel = &mvs.selected[name];
        let pkg_dir = provider
            .loaded_dirs
            .get(&(name.clone(), rel.version.clone(), rel.rev.clone()))
            .cloned()
            .or_else(|| member_dirs.get(name).map(|(d, _, _)| d.clone()))
            .ok_or_else(|| ManifestError {
                code: "E0150",
                message: format!("internal error: missing resolved directory for `{name}`"),
            })?;
        let pkg_manifest = provider
            .loaded_manifests
            .get(&pkg_dir)
            .cloned()
            .or_else(|| member_dirs.get(name).map(|(_, m, _)| m.clone()))
            .ok_or_else(|| ManifestError {
                code: "E0150",
                message: format!("internal error: missing manifest for `{name}`"),
            })?;

        validate_no_build_scripts(&pkg_dir, name)?;
        let is_member = member_dirs.contains_key(name);
        let is_root_pkg = ws_root_dir == pkg_dir;

        // Check for unauthorized capability widening in non-root manifests!
        if !is_root_pkg {
            for dep in pkg_manifest.dependencies.values() {
                if !dep.allow_effects.is_empty() {
                    let target = dep.target_package_name();
                    let root_allowed = root_grants.get(target);
                    for eff in &dep.allow_effects {
                        if eff != "Alloc" && !root_allowed.is_some_and(|s| s.contains(eff)) {
                            widening_violations.push(CapabilityWideningViolation {
                                requester: name.clone(),
                                target: target.to_string(),
                                effect: eff.clone(),
                            });
                        }
                    }
                }
            }
        }

        let granted_set = package_grants(&root_grants, name, is_member);
        let mut allow_effects: Vec<String> = granted_set.iter().cloned().collect();
        allow_effects.sort();

        let trusted_ffi = trusted_by_root(&root_manifest, name, false);
        let trusted_unverified = trusted_by_root(&root_manifest, name, true);
        let trusted = trusted_ffi || trusted_unverified;

        policy_map.insert(
            name.clone(),
            DependencyPolicy {
                package: name.clone(),
                is_dependency: !is_member,
                allow_effects: granted_set,
                trusted_ffi: if is_root_pkg {
                    trusted_ffi || !root_trust_modules.is_empty()
                } else {
                    trusted_ffi
                },
                trusted_unverified: if is_member { true } else { trusted_unverified },
                ffi_libs: pkg_manifest.ffi_libs.values().cloned().collect(),
                dir: pkg_dir.clone(),
            },
        );

        let pending_manifest = opts
            .manifest_override
            .as_ref()
            .filter(|(path, _)| *path == pkg_dir.join("trout.toml"))
            .map(|(_, text)| text.as_bytes());
        let source_hash = compute_tree_merkle_hash_with_manifest(&pkg_dir, pending_manifest)?;
        let spec_closure_hash = compute_package_spec_closure(&pkg_dir, &verifier_policy)?;

        // Build alias map for this package's imports
        let mut dep_aliases = BTreeMap::new();
        for (alias, spec) in &pkg_manifest.dependencies {
            let eff_spec = resolve_workspace_dep_spec(spec, &ws_deps)?;
            let dep_pkg = resolve_dep_target_name(&eff_spec, &pkg_dir, &ws_root_dir, &provider);
            dep_aliases.insert(alias.clone(), dep_pkg);
        }
        if opts.include_dev_deps {
            for (alias, spec) in &pkg_manifest.dev_dependencies {
                let eff_spec = resolve_workspace_dep_spec(spec, &ws_deps)?;
                let dep_pkg = resolve_dep_target_name(&eff_spec, &pkg_dir, &ws_root_dir, &provider);
                dep_aliases.insert(alias.clone(), dep_pkg);
            }
        }

        let mut dep_edges_str: Vec<String> = rel
            .deps
            .iter()
            .filter_map(|e| {
                mvs.selected
                    .get(&e.package)
                    .map(|r| format!("{} {}", r.package, r.version))
            })
            .collect();
        dep_edges_str.sort();
        dep_edges_str.dedup();

        let (source_label, rel_path) = if is_member {
            let rp = member_dirs
                .get(name)
                .map(|(_, _, r)| r.clone())
                .unwrap_or_else(|| ".".to_string());
            ("workspace".to_string(), Some(rp))
        } else if let Some(pin) = &rel.registry {
            (format!("registry+{}", pin.registry_id), None)
        } else if let Some(git_url) = rel.source_key.strip_prefix("git+") {
            let rev = rel.rev.as_deref().unwrap_or("");
            (format!("git+{git_url}#{rev}"), None)
        } else {
            let rp = relative_display(&ws_root_dir, &pkg_dir);
            ("path".to_string(), Some(rp))
        };

        let mut ffi_libs_names: Vec<String> = pkg_manifest
            .ffi_libs
            .values()
            .map(|f| format!("{}:{}", f.lib, f.kind))
            .collect();
        ffi_libs_names.sort();
        let ffi_archive_pins: Vec<String> = pkg_manifest
            .ffi_libs
            .values()
            .flat_map(|f| {
                f.targets.iter().filter_map(move |(triple, t)| {
                    t.sha256
                        .as_ref()
                        .filter(|_| t.archive.is_some())
                        .map(|h| format!("{}@{triple}={h}", f.name))
                })
            })
            .collect();

        locked_entries.push(LockedPackage {
            name: name.clone(),
            version: rel.version.to_string(),
            source: source_label.clone(),
            path: rel_path.clone(),
            rev: rel.rev.clone(),
            tag: rel.tag.clone(),
            registry: rel.registry.clone(),
            source_hash: source_hash.clone(),
            spec_closure_hash: spec_closure_hash.clone(),
            allow_effects: allow_effects.clone(),
            trusted,
            ffi_libs: ffi_libs_names,
            ffi_archives: ffi_archive_pins,
            dependencies: dep_edges_str.clone(),
        });

        resolved_packages.insert(
            name.clone(),
            ResolvedPackage {
                name: name.clone(),
                version: rel.version.clone(),
                root_dir: pkg_dir,
                manifest: pkg_manifest,
                is_workspace_member: is_member,
                source_label,
                rel_path,
                rev: rel.rev.clone(),
                tag: rel.tag.clone(),
                source_hash,
                spec_closure_hash,
                allow_effects,
                trusted,
                dep_aliases,
                dependencies: dep_edges_str,
                registry: rel.registry.clone(),
                declared: provider
                    .registry_declared
                    .get(&(name.clone(), rel.version.clone()))
                    .cloned(),
            },
        );
    }

    let computed_lock = Lockfile::from_packages(locked_entries);

    // Verify existing trout.lock when not explicitly writing/updating it
    let updating = opts.write_lock
        || opts.relock
        || opts.mode == MvsMode::UpgradeAll
        || !opts.upgrade_targets.is_empty();
    if let Some(prev_lock) = &existing_lock
        && !updating
    {
        verify_resolved_against_lock(&resolved_packages, prev_lock, opts.locked)?;
    }
    if opts.write_lock {
        write_atomic(&lockfile_path, computed_lock.to_toml().as_bytes()).map_err(|e| {
            ManifestError {
                code: "L0201",
                message: format!("failed writing `{}`: {e}", lockfile_path.display()),
            }
        })?;
    }

    let package_policy = PackagePolicy {
        standalone_process: false,
        packages: policy_map,
        widening_violations,
        root_trust_packages,
        root_trust_unverified,
        root_trust_ffi,
        root_trust_modules,
    };

    Ok(ResolvedWorkspace {
        root_dir: ws_root_dir,
        root_manifest,
        lockfile: computed_lock,
        lockfile_path,
        cache_dir,
        member_names,
        packages: resolved_packages,
        topo_order: mvs.topo_order,
        package_policy,
    })
}

/// The root `trout.toml` and root directory (canonical) of the workspace `manifest_or_dir`
/// belongs to: the enclosing `[workspace]` that lists it as a member, else its own.
pub fn locate_workspace(manifest_or_dir: &Path) -> Result<(PathBuf, PathBuf), ManifestError> {
    let input_manifest = if manifest_or_dir.is_dir() {
        manifest_or_dir.join("trout.toml")
    } else {
        manifest_or_dir.to_path_buf()
    };
    let input_dir = manifest_dir(&input_manifest).to_path_buf();
    let input_canon_dir = input_dir.canonicalize().map_err(|e| ManifestError {
        code: "E0148",
        message: format!("failed locating `{}`: {e}", input_manifest.display()),
    })?;

    // Check if this manifest is a member inside an enclosing workspace
    let (ws_manifest_path, ws_root_dir) =
        if let Some(enclosing) = find_enclosing_workspace(&input_canon_dir)? {
            let parent = manifest_dir(&enclosing)
                .canonicalize()
                .map_err(|e| ManifestError {
                    code: "E0148",
                    message: format!("failed locating workspace root: {e}"),
                })?;
            (enclosing, parent)
        } else {
            (input_canon_dir.join("trout.toml"), input_canon_dir.clone())
        };
    Ok((ws_manifest_path, ws_root_dir))
}

/// Reads the workspace, then runs MVS over every member's dependencies. Registry sources
/// are materialized only with `opts.registry_materialize`.
fn select_workspace(
    manifest_or_dir: &Path,
    opts: &ResolveOptions,
) -> Result<Selection, ManifestError> {
    let (ws_manifest_path, ws_root_dir) = locate_workspace(manifest_or_dir)?;

    let root_src = read_manifest_src(&ws_manifest_path, opts).map_err(|e| ManifestError {
        code: "E0148",
        message: format!("failed reading `{}`: {e}", ws_manifest_path.display()),
    })?;
    let root_manifest = TroutManifest::parse_toml(&root_src)?;
    validate_no_build_scripts(&ws_root_dir, &root_manifest.package_name)?;

    let cache_dir = opts
        .cache_dir
        .clone()
        .unwrap_or_else(|| global_cache_dir(Some(&ws_root_dir)));
    let lockfile_path = ws_root_dir.join("trout.lock");

    // Read existing trout.lock if present (always verify its top-level lock_hash!)
    let existing_lock: Option<Lockfile> = if lockfile_path.is_file() {
        let text = fs::read_to_string(&lockfile_path).map_err(|e| ManifestError {
            code: "L0201",
            message: format!("failed reading `{}`: {e}", lockfile_path.display()),
        })?;
        Some(Lockfile::parse_toml_at(&text, &lockfile_path)?)
    } else if opts.locked {
        return Err(ManifestError {
            code: "L0202",
            message: format!(
                "`--locked` requires `{}` to exist; run `trout fetch` first",
                lockfile_path.display()
            ),
        });
    } else {
        None
    };

    let vendor_index = load_vendor_index(&ws_root_dir)?;

    // Discover workspace members (canonical paths + manifests)
    let mut member_dirs: BTreeMap<String, (PathBuf, TroutManifest, String)> = BTreeMap::new();
    let mut member_names: Vec<String> = Vec::new();
    if let Some(ws_cfg) = &root_manifest.workspace {
        for rel in &ws_cfg.members {
            let mdir = ws_root_dir
                .join(rel)
                .canonicalize()
                .map_err(|e| ManifestError {
                    code: "E0148",
                    message: format!("workspace member `{rel}` not found: {e}"),
                })?;
            let msrc =
                read_manifest_src(&mdir.join("trout.toml"), opts).map_err(|e| ManifestError {
                    code: "E0148",
                    message: format!("failed reading member `{rel}/trout.toml`: {e}"),
                })?;
            let m = TroutManifest::parse_toml(&msrc)?;
            validate_no_build_scripts(&mdir, &m.package_name)?;
            if member_dirs.contains_key(&m.package_name) {
                return Err(ManifestError {
                    code: "E0149",
                    message: format!("duplicate workspace member package `{}`", m.package_name),
                });
            }
            member_names.push(m.package_name.clone());
            member_dirs.insert(m.package_name.clone(), (mdir, m, rel.clone()));
        }
    }
    if root_manifest.has_package && !member_dirs.contains_key(&root_manifest.package_name) {
        member_names.push(root_manifest.package_name.clone());
        member_dirs.insert(
            root_manifest.package_name.clone(),
            (ws_root_dir.clone(), root_manifest.clone(), ".".to_string()),
        );
    }
    if member_names.is_empty() {
        return Err(ManifestError {
            code: "E0149",
            message: "trout.toml must define `[package]` or non-empty `[workspace].members`"
                .to_string(),
        });
    }
    member_names.sort();

    let ws_deps: BTreeMap<String, DependencySpec> = root_manifest
        .workspace
        .as_ref()
        .map(|w| w.dependencies.clone())
        .unwrap_or_default();

    let mut provider = FsGitProvider {
        ws_root: ws_root_dir.clone(),
        ws_deps: ws_deps.clone(),
        git: GitCache::new(cache_dir.clone(), opts.offline),
        force_fetch: opts.force_fetch,
        include_dev_deps: opts.include_dev_deps,
        vendor_index: vendor_index.clone(),
        existing_lock: existing_lock.clone(),
        member_by_dir: member_dirs
            .iter()
            .map(|(n, (d, m, _))| (d.clone(), (n.clone(), m.clone())))
            .collect(),
        loaded_dirs: BTreeMap::new(),
        loaded_manifests: BTreeMap::new(),
        registry: opts.registry.clone(),
        registry_pins: opts.registry_pins.clone(),
        registry_declared: BTreeMap::new(),
        manifest_override: opts.manifest_override.clone(),
    };

    // Build root MVS edges from all workspace members (and root dependencies)
    let mut root_edges: Vec<MvsEdge> = Vec::new();
    for (name, (mdir, manifest, _)) in &member_dirs {
        let mut edges = collect_dep_edges(
            manifest,
            mdir,
            &ws_root_dir,
            &ws_deps,
            opts.include_dev_deps,
            &mut provider,
        )?;
        root_edges.push(MvsEdge {
            package: name.clone(),
            source_key: format!("path:{}", mdir.display()),
            pin: PinKind::Path {
                canonical_dir: mdir.display().to_string(),
                version_req: None,
            },
        });
        root_edges.append(&mut edges);
    }

    let locked_map: BTreeMap<String, (SemVer, Option<String>)> = existing_lock
        .as_ref()
        .map(|lf| {
            lf.packages
                .iter()
                .filter_map(|p| {
                    let v = SemVer::parse(&p.version).ok()?;
                    Some((p.name.clone(), (v, p.rev.clone())))
                })
                .collect()
        })
        .unwrap_or_default();

    let mvs = resolve_mvs(
        &root_edges,
        &mut provider,
        opts.mode,
        &opts.upgrade_targets,
        &locked_map,
    )?;
    if opts.registry_materialize {
        materialize_registry_packages(&mvs, &mut provider)?;
    }
    Ok(Selection {
        ws_manifest_path,
        ws_root_dir,
        root_manifest,
        cache_dir,
        lockfile_path,
        existing_lock,
        member_dirs,
        member_names,
        ws_deps,
        provider,
        mvs,
    })
}

/// Fetches the source of every selected registry release, once MVS has converged.
/// The directories then go through the same pipeline as git checkouts.
fn materialize_registry_packages(
    mvs: &MvsResolution,
    provider: &mut FsGitProvider,
) -> Result<(), ManifestError> {
    for rel in mvs.selected.values() {
        let Some(pin) = &rel.registry else {
            continue;
        };
        provider.check_vendored_pin(&rel.package, &rel.version, pin)?;
        let backend = provider.registry.clone().ok_or_else(|| ManifestError {
            code: "E0150",
            message: format!(
                "internal error: registry package `{}` selected without a registry",
                rel.package
            ),
        })?;
        let dir = backend.materialize(&rel.package, &rel.version, pin)?;
        let canon = dir.canonicalize().map_err(|e| ManifestError {
            code: "E0148",
            message: format!(
                "failed locating registry package `{}` {} at `{}`: {e}",
                rel.package,
                rel.version,
                dir.display()
            ),
        })?;
        provider.load_manifest_at(&canon)?;
        provider
            .loaded_dirs
            .insert((rel.package.clone(), rel.version.clone(), None), canon);
    }
    Ok(())
}

pub(crate) fn resolve_project_via_workspace(
    manifest_path: &Path,
    opts: &ResolveOptions,
) -> Result<ResolvedProject, ManifestError> {
    let ws = resolve_workspace(manifest_path, opts)?;
    let chosen_member = if let Some(target) = &opts.target_package {
        target.clone()
    } else {
        // If `manifest_path` itself is a `[package]` member, compile that member!
        let src = fs::read_to_string(manifest_path).map_err(|e| ManifestError {
            code: "E0148",
            message: format!("failed reading `{}`: {e}", manifest_path.display()),
        })?;
        let m = TroutManifest::parse_toml(&src)?;
        if m.has_package && ws.packages.contains_key(&m.package_name) {
            m.package_name
        } else {
            ws.default_member_name()?
        }
    };
    ws.project_for_member(&chosen_member)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendoredPackage {
    pub name: String,
    pub version: String,
    pub dir: PathBuf,
    pub source_hash: String,
}

#[derive(Debug, Clone)]
pub struct VendorResult {
    pub workspace: ResolvedWorkspace,
    pub vendor_dir: PathBuf,
    pub packages: Vec<VendoredPackage>,
}

/// Copies every external path and git dependency into `<out_dir>/<name>-<version>/` and
/// writes `<out_dir>/vendor.toml`, which also lists registry packages by their pins (their
/// signed metadata and archives are vendored by the caller, see `trout vendor`). The new
/// directory replaces `<out_dir>` through [`VendorStage`]. With `opts.write_lock` (not
/// `--locked`), `trout.lock` is written by the resolution before anything is copied, so a
/// failure while vendoring can leave the new lock beside the old vendor directory.
pub fn vendor_workspace(
    manifest_or_dir: &Path,
    out_dir: Option<&Path>,
    opts: &ResolveOptions,
) -> Result<VendorResult, ManifestError> {
    let mut vendor_opts = opts.clone();
    vendor_opts.write_lock = !opts.locked;
    let ws = resolve_workspace(manifest_or_dir, &vendor_opts)?;
    let vendor_dir = out_dir
        .map(PathBuf::from)
        .unwrap_or_else(|| ws.root_dir.join("vendor"));
    let packages = VendorStage::build(&ws, &vendor_dir)?.commit()?;
    Ok(VendorResult {
        workspace: ws,
        vendor_dir,
        packages,
    })
}

/// A vendor directory built in a staging directory (see [`VendorStage::build`]). Dropped
/// without [`VendorStage::commit`], the staging directory is removed and the destination
/// is left as it was.
#[derive(Debug)]
pub struct VendorStage {
    dest: PathBuf,
    /// The directory holding staging and the moved-aside old directory.
    scratch: PathBuf,
    staging: PathBuf,
    packages: Vec<VendoredPackage>,
    committed: bool,
}

impl VendorStage {
    /// Copies every external path and git package of `ws` into a new staging directory and
    /// writes its `vendor.toml`. A registry package is listed by its pin (`registry_id`,
    /// `record_sha256`, `archive_sha256`) and not copied. The staging directory is created
    /// under `<workspace>/target/` when `vendor_dir` is inside the workspace (excluded from
    /// every tree hash), else beside `vendor_dir`. An existing `vendor_dir` must be a vendor
    /// directory (holding `vendor.toml`) or empty, since commit replaces it.
    pub fn build(ws: &ResolvedWorkspace, vendor_dir: &Path) -> Result<Self, ManifestError> {
        let failed = |what: &str, path: &Path, e: std::io::Error| ManifestError {
            code: "E0150",
            message: format!("failed {what} `{}`: {e}", path.display()),
        };
        if vendor_dir.exists() {
            let replaceable = vendor_dir.join("vendor.toml").is_file()
                || fs::read_dir(vendor_dir).is_ok_and(|mut d| d.next().is_none());
            if !replaceable {
                return Err(ManifestError {
                    code: "E0150",
                    message: format!(
                        "refusing to replace `{}`: it is not an empty directory or a vendor directory (no `vendor.toml`)",
                        vendor_dir.display()
                    ),
                });
            }
        }
        let parent = vendor_dir
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|e| failed("creating", parent, e))?;
        let scratch = scratch_dir(&ws.root_dir, vendor_dir)?;
        let staging = scratch_path(&scratch, "vendor-staging");
        fs::create_dir(&staging).map_err(|e| failed("creating", &staging, e))?;
        let mut stage = Self {
            dest: vendor_dir.to_path_buf(),
            scratch,
            staging,
            packages: Vec::new(),
            committed: false,
        };
        let mut index_toml =
            String::from("# Trout Vendor Index v1 (offline reproducible sources)\n");
        for pkg in ws.packages.values() {
            if pkg.is_workspace_member {
                continue;
            }
            index_toml.push_str("\n[[vendored]]\n");
            let mut field = |key: &str, value: &str| -> Result<(), ManifestError> {
                index_toml.push_str(&format!("{key} = {}\n", vendor_toml_string(value)?));
                Ok(())
            };
            field("name", &pkg.name)?;
            field("version", &pkg.version.to_string())?;
            if let Some(pin) = &pkg.registry {
                // A registry release is vendored as its signed metadata and archive (the
                // vendored feed), never as a source tree: it is extracted and checked
                // against its record like any other registry release.
                field("source", &pkg.source_label)?;
                field("registry_id", &pin.registry_id)?;
                field("record_sha256", &pin.record_sha256)?;
                field("archive_sha256", &pin.archive_sha256)?;
                continue;
            }
            let slug = format!("{}-{}", pkg.name, pkg.version);
            let mut parts = Path::new(&slug).components();
            if !matches!(
                (parts.next(), parts.next()),
                (Some(std::path::Component::Normal(_)), None)
            ) {
                return Err(ManifestError {
                    code: "E0149",
                    message: format!(
                        "package `{}` {} cannot be vendored: `{slug}` is not a plain directory name",
                        pkg.name, pkg.version
                    ),
                });
            }
            let copy = stage.staging.join(&slug);
            copy_package_tree(&pkg.root_dir, &copy)?;
            let actual_hash = compute_tree_merkle_hash(&copy)?;
            if actual_hash != pkg.source_hash {
                return Err(ManifestError {
                    code: "L0201",
                    message: format!(
                        "vendored source hash mismatch for `{}` (expected {}, got {actual_hash})",
                        pkg.name, pkg.source_hash
                    ),
                });
            }
            field("dir", &slug)?;
            field("source", &pkg.source_label)?;
            field("source_hash", &pkg.source_hash)?;
            if let Some(rev) = &pkg.rev {
                field("rev", rev)?;
            }
            stage.packages.push(VendoredPackage {
                name: pkg.name.clone(),
                version: pkg.version.to_string(),
                dir: vendor_dir.join(&slug),
                source_hash: pkg.source_hash.clone(),
            });
        }
        let index_path = stage.staging.join("vendor.toml");
        fs::write(&index_path, index_toml).map_err(|e| failed("writing", &index_path, e))?;
        Ok(stage)
    }

    /// The staging directory, where more vendored content may be added before commit.
    pub fn path(&self) -> &Path {
        &self.staging
    }

    /// Replaces the destination with the staged directory: the old directory is moved
    /// aside, the staging directory renamed into place, then the old one removed. If the
    /// rename fails, the old directory is put back.
    pub fn commit(mut self) -> Result<Vec<VendoredPackage>, ManifestError> {
        let failed = |what: &str, path: &Path, e: std::io::Error| ManifestError {
            code: "E0150",
            message: format!("failed {what} `{}`: {e}", path.display()),
        };
        let old = if self.dest.exists() {
            let old = scratch_path(&self.scratch, "vendor-old");
            fs::rename(&self.dest, &old).map_err(|e| failed("moving aside", &self.dest, e))?;
            Some(old)
        } else {
            None
        };
        if let Err(e) = fs::rename(&self.staging, &self.dest) {
            let mut err = failed("renaming into place", &self.dest, e);
            if let Some(old) = &old
                && let Err(r) = fs::rename(old, &self.dest)
            {
                err.message.push_str(&format!(
                    "; the previous vendor directory could not be put back and is at `{}`: {r}",
                    old.display()
                ));
            }
            return Err(err);
        }
        self.committed = true;
        if let Some(old) = old {
            let _ = fs::remove_dir_all(old);
        }
        Ok(std::mem::take(&mut self.packages))
    }
}

impl Drop for VendorStage {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_dir_all(&self.staging);
        }
    }
}

/// The directory a vendor stage and the moved-aside old directory are created in:
/// `<workspace>/target/` (created if missing; E0150 unless it is a real directory of the
/// workspace) when `vendor_dir` is inside the workspace,
/// since `target/` is excluded from every tree hash and copy at any depth and is normally
/// on the filesystem of `<workspace>/vendor`; else the parent of `vendor_dir`, the
/// directory the caller chose to write into.
fn scratch_dir(ws_root: &Path, vendor_dir: &Path) -> Result<PathBuf, ManifestError> {
    let failed = |what: &str, path: &Path, e: std::io::Error| ManifestError {
        code: "E0150",
        message: format!("failed {what} `{}`: {e}", path.display()),
    };
    let parent = vendor_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = parent
        .canonicalize()
        .map_err(|e| failed("locating", parent, e))?;
    let ws_root = ws_root
        .canonicalize()
        .map_err(|e| failed("locating", ws_root, e))?;
    if !parent.starts_with(&ws_root) {
        return Ok(parent);
    }
    // `target` must be a real directory of the workspace: a cloned repository can ship
    // `target` as a symlink to anywhere, and the stage is created, renamed into and
    // removed there.
    let target = ws_root.join("target");
    let not_a_dir = || ManifestError {
        code: "E0150",
        message: format!(
            "refusing to vendor: `{}` is not a directory of the workspace (a symlink or a file)",
            target.display()
        ),
    };
    match fs::symlink_metadata(&target) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => return Err(not_a_dir()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(&target).map_err(|e| failed("creating", &target, e))?;
        }
        Err(e) => return Err(failed("inspecting", &target, e)),
    }
    let canonical = target
        .canonicalize()
        .map_err(|e| failed("locating", &target, e))?;
    if canonical != target {
        return Err(not_a_dir());
    }
    Ok(canonical)
}

/// A `vendor.toml` string: quoted, with backslashes and `"` escaped. Control characters are refused,
/// since one entry field is one line.
fn vendor_toml_string(value: &str) -> Result<String, ManifestError> {
    if value.chars().any(char::is_control) {
        return Err(ManifestError {
            code: "E0149",
            message: format!("cannot write {value:?} to vendor.toml: it has a control character"),
        });
    }
    Ok(format!(
        "\"{}\"",
        value.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

/// `<dir>/.<what>-<pid>-<n>`, not yet existing.
fn scratch_path(dir: &Path, what: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    loop {
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let candidate = dir.join(format!(".{what}-{}-{n}", std::process::id()));
        if !candidate.exists() {
            return candidate;
        }
    }
}

fn verify_resolved_against_lock(
    resolved: &BTreeMap<String, ResolvedPackage>,
    lock: &Lockfile,
    strict_locked: bool,
) -> Result<(), ManifestError> {
    // Check external dependencies before workspace members so capability/source drift on
    // dependencies always surfaces its most specific diagnostic first.
    let mut ordered: Vec<&ResolvedPackage> = resolved.values().collect();
    ordered.sort_by_key(|p| (p.is_workspace_member, p.name.as_str()));

    for pkg in ordered {
        let should_check = !pkg.is_workspace_member || strict_locked;
        if !should_check {
            continue;
        }
        let Some(locked) = lock.find_package(&pkg.name) else {
            return Err(ManifestError {
                code: "L0202",
                message: format!(
                    "package `{}` is missing from `trout.lock`; run `trout fetch` or `trout update`",
                    pkg.name
                ),
            });
        };
        if locked.version != pkg.version.to_string() {
            return Err(ManifestError {
                code: "L0202",
                message: format!(
                    "locked version mismatch for `{}`: lockfile pins {}, workspace resolved {}",
                    pkg.name, locked.version, pkg.version
                ),
            });
        }
        if locked.rev != pkg.rev {
            return Err(ManifestError {
                code: "L0202",
                message: format!(
                    "locked git revision mismatch for `{}`: lockfile pins {:?}, resolved {:?}",
                    pkg.name, locked.rev, pkg.rev
                ),
            });
        }
        if let Some(err) =
            registry_lock_mismatch(&pkg.name, locked.registry.as_ref(), pkg.registry.as_ref())
        {
            return Err(err);
        }
        if strict_locked && locked.allow_effects != pkg.allow_effects {
            return Err(ManifestError {
                code: "L0204",
                message: format!(
                    "locked capability set mismatch for `{}`: manifest {:?} != locked {:?}",
                    pkg.name, pkg.allow_effects, locked.allow_effects
                ),
            });
        }
        if locked.source_hash != pkg.source_hash {
            return Err(ManifestError {
                code: "L0201",
                message: format!(
                    "tampered dependency source detected for `{}`: SHA-256 source-tree Merkle hash {} != locked {}",
                    pkg.name, pkg.source_hash, locked.source_hash
                ),
            });
        }
        if locked.spec_closure_hash != pkg.spec_closure_hash {
            return Err(ManifestError {
                code: "L0203",
                message: format!(
                    "locked spec closure mismatch for `{}`: computed {} != locked {}",
                    pkg.name, pkg.spec_closure_hash, locked.spec_closure_hash
                ),
            });
        }
    }
    Ok(())
}

/// E0175 when a package's registry pin differs from `trout.lock`, naming the first differing field.
fn registry_lock_mismatch(
    name: &str,
    locked: Option<&RegistryPin>,
    resolved: Option<&RegistryPin>,
) -> Option<ManifestError> {
    if locked == resolved {
        return None;
    }
    let (field, locked_val, resolved_val) = match (locked, resolved) {
        (Some(l), Some(r)) if l.registry_id != r.registry_id => {
            ("registry", l.registry_id.as_str(), r.registry_id.as_str())
        }
        (Some(l), Some(r)) if l.record_sha256 != r.record_sha256 => (
            "record_sha256",
            l.record_sha256.as_str(),
            r.record_sha256.as_str(),
        ),
        (Some(l), Some(r)) => (
            "archive_sha256",
            l.archive_sha256.as_str(),
            r.archive_sha256.as_str(),
        ),
        (Some(l), None) => ("source", l.registry_id.as_str(), "a non-registry source"),
        (None, Some(r)) => ("source", "a non-registry source", r.registry_id.as_str()),
        (None, None) => return None,
    };
    Some(ManifestError {
        code: "E0175",
        message: format!(
            "locked registry pin mismatch for `{name}`: `{field}` lockfile pins {locked_val}, resolved {resolved_val}"
        ),
    })
}

/// Computes a deterministic SHA-256 spec closure hash over a package's public surface,
/// contracts, `spec` blocks, `ghost fn`s, and verifier policy.
pub fn compute_package_spec_closure(
    pkg_dir: &Path,
    policy: &VerifierPolicy,
) -> Result<String, ManifestError> {
    let mut tr_files = Vec::new();
    collect_pkg_tr_files(pkg_dir, pkg_dir, &mut tr_files)?;
    tr_files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut asts = Vec::with_capacity(tr_files.len());
    for (_, path) in &tr_files {
        let src = fs::read_to_string(path).map_err(|e| ManifestError {
            code: "E0150",
            message: format!("failed reading `{}`: {e}", path.display()),
        })?;
        let ast = parse_source(&src).map_err(|e| ManifestError {
            code: "E0101",
            message: format!(
                "parse error in `{}` ({}): {}",
                path.display(),
                e.code,
                e.message
            ),
        })?;
        asts.push(ast);
    }

    let spec_lock = compute_spec_lock(&asts, &[], policy);
    let mut h = Sha256::new();
    h.update(b"trout-pkg-spec-closure-v1\0");
    h.update(policy.canonical_str().as_bytes());
    h.update(b"\0");
    h.update(spec_lock.manifest_hash.as_bytes());
    h.update(b"\0");
    for ((rel, _), ast) in tr_files.iter().zip(&asts) {
        h.update(rel.as_bytes());
        h.update(b"\0");
        for item in &ast.items {
            if item.is_pub || matches!(item.kind, TopItemKind::Spec(_) | TopItemKind::GhostFn(_)) {
                let mut stripped = item.clone();
                strip_item_bodies(&mut stripped);
                let sf = SourceFile {
                    std_module: None,
                    bundled_std: false,
                    package_id: None,
                    imports: Vec::new(),
                    items: vec![stripped],
                    trailing_comments: Vec::new(),
                };
                h.update(format_file(&sf).as_bytes());
                h.update(b"\0");
            }
        }
    }
    Ok(format!("sha256:{}", h.finalize_hex()))
}

fn strip_item_bodies(item: &mut TopItem) {
    item.comments.clear();
    match &mut item.kind {
        TopItemKind::Fn(f) => {
            f.body.stmts.clear();
            f.body.tail = None;
        }
        TopItemKind::Impl(imp) => {
            for m in &mut imp.members {
                m.comments.clear();
                if let ImplMemberKind::Fn(f) = &mut m.kind {
                    f.body.stmts.clear();
                    f.body.tail = None;
                }
            }
        }
        _ => {}
    }
}

fn collect_pkg_tr_files(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), ManifestError> {
    let entries = fs::read_dir(dir).map_err(|e| ManifestError {
        code: "E0150",
        message: format!("failed reading `{}`: {e}", dir.display()),
    })?;
    for entry in entries {
        let path = entry
            .map_err(|e| ManifestError {
                code: "E0150",
                message: format!("failed reading dir entry: {e}"),
            })?
            .path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if matches!(
            name,
            ".git" | "target" | ".trout-cache" | "vendor" | "proofs"
        ) {
            continue;
        }
        if path.is_dir() {
            collect_pkg_tr_files(root, &path, out)?;
        } else if name.ends_with(".tr") {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            out.push((rel, path));
        }
    }
    Ok(())
}

fn load_package_bound_units(
    pkg: &ResolvedPackage,
    mangle_pkg: bool,
    out: &mut Vec<BoundUnit>,
) -> Result<(), ManifestError> {
    let entry_path = pkg.manifest.resolved_entry_path(&pkg.root_dir);
    let src_root = entry_path
        .parent()
        .unwrap_or(pkg.root_dir.as_path())
        .to_path_buf();
    let dep_alias_set: BTreeSet<String> = pkg.dep_aliases.keys().cloned().collect();

    let mut visited = BTreeSet::new();
    let mut visiting = Vec::new();
    let mut ordered = Vec::new();
    visit_local_module(
        &entry_path,
        &src_root,
        &pkg.root_dir,
        &dep_alias_set,
        &mut visited,
        &mut visiting,
        &mut ordered,
    )?;

    let canon_entry = entry_path.canonicalize().unwrap_or(entry_path);
    // Compute local submodule keys for files other than the package entry
    let mut local_submodules = BTreeMap::new();
    let mut unit_keys = Vec::with_capacity(ordered.len());
    for (fpath, _, _) in &ordered {
        let mod_key = if !mangle_pkg {
            None
        } else if fpath == &canon_entry {
            Some(pkg.name.clone())
        } else {
            let stem = fpath
                .strip_prefix(&src_root)
                .unwrap_or(fpath)
                .with_extension("")
                .to_string_lossy()
                .replace(['/', '\\'], "::");
            let clean = stem.strip_suffix(".spec").unwrap_or(&stem);
            if clean
                == canon_entry
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
            {
                Some(pkg.name.clone())
            } else {
                let full = format!("{}::{clean}", pkg.name);
                local_submodules.insert(clean.to_string(), full.clone());
                Some(full)
            }
        };
        unit_keys.push(mod_key);
    }

    for ((path, source, mut ast), module_key) in ordered.into_iter().zip(unit_keys) {
        ast.package_id = Some(pkg.name.clone());
        out.push(BoundUnit {
            path,
            source,
            ast,
            module_key,
            dep_aliases: pkg.dep_aliases.clone(),
            local_submodules: local_submodules.clone(),
        });
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct VendoredEntry {
    name: String,
    version: SemVer,
    dir: PathBuf,
    source: String,
    rev: Option<String>,
    /// For a `registry+<id>` entry: the release it pins. Such an entry has no source copy.
    registry: Option<RegistryPin>,
}

/// The fields of one `[[vendored]]` entry as written.
#[derive(Default)]
struct RawVendoredEntry {
    fields: BTreeMap<String, String>,
}

impl RawVendoredEntry {
    fn get(&self, key: &str) -> Option<&str> {
        self.fields.get(key).map(String::as_str)
    }

    fn into_entry(self, vendor_dir: &Path) -> Result<Option<VendoredEntry>, ManifestError> {
        let Some(name) = self.get("name").filter(|n| !n.is_empty()) else {
            return Ok(None);
        };
        let name = name.to_string();
        let invalid = |message: String| ManifestError {
            code: "E0149",
            message: format!("vendor.toml entry for `{name}`: {message}; re-run `trout vendor`"),
        };
        let version = SemVer::parse(self.get("version").unwrap_or_default())
            .map_err(|e| invalid(format!("invalid version: {e}")))?;
        let source = self.get("source").unwrap_or_default().to_string();
        let pin_fields = ["registry_id", "record_sha256", "archive_sha256"];
        let registry = match source.strip_prefix("registry+") {
            Some(source_id) => {
                let field = |f: &str| {
                    self.get(f)
                        .filter(|v| !v.is_empty())
                        .map(str::to_string)
                        .ok_or_else(|| {
                            invalid(format!(
                                "source `{source}` has no `{f}`, so the copy is not pinned to a release"
                            ))
                        })
                };
                let pin = RegistryPin {
                    registry_id: field("registry_id")?,
                    record_sha256: field("record_sha256")?,
                    archive_sha256: field("archive_sha256")?,
                };
                if pin.registry_id != source_id {
                    return Err(invalid(format!(
                        "`registry_id` `{}` does not match source `{source}`",
                        pin.registry_id
                    )));
                }
                Some(pin)
            }
            None => {
                if let Some(field) = pin_fields.iter().find(|f| self.get(f).is_some()) {
                    return Err(invalid(format!(
                        "`{field}` is set, but source `{source}` is not a registry"
                    )));
                }
                None
            }
        };
        let dir = match &registry {
            // A registry release has no source copy.
            Some(_) => vendor_dir.to_path_buf(),
            None => {
                let dir = self.get("dir").unwrap_or_default();
                let mut parts = Path::new(dir).components();
                if !matches!(
                    (parts.next(), parts.next()),
                    (Some(std::path::Component::Normal(_)), None)
                ) {
                    return Err(invalid(format!(
                        "`dir` `{dir}` is not a directory name inside `vendor/`"
                    )));
                }
                vendor_dir.join(dir)
            }
        };
        Ok(Some(VendoredEntry {
            dir,
            rev: self.get("rev").map(str::to_string),
            name,
            version,
            source,
            registry,
        }))
    }
}

fn load_vendor_index(ws_root: &Path) -> Result<BTreeMap<String, VendoredEntry>, ManifestError> {
    let vendor_dir = ws_root.join("vendor");
    let index_path = vendor_dir.join("vendor.toml");
    let mut out = BTreeMap::new();
    if !index_path.is_file() {
        return Ok(out);
    }
    let text = fs::read_to_string(&index_path).map_err(|e| ManifestError {
        code: "E0150",
        message: format!("failed reading `{}`: {e}", index_path.display()),
    })?;
    let mut raw: Vec<RawVendoredEntry> = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line == "[[vendored]]" {
            raw.push(RawVendoredEntry::default());
            continue;
        }
        if let Some((k, v)) = line.split_once('=')
            && let Some(entry) = raw.last_mut()
        {
            let val = crate::manifest::parse_toml_string(v, n + 1).map_err(|e| ManifestError {
                code: "E0149",
                message: format!("`{}`: {}", index_path.display(), e.message),
            })?;
            entry.fields.insert(k.trim().to_string(), val);
        }
    }
    for entry in raw {
        if let Some(e) = entry.into_entry(&vendor_dir)? {
            out.insert(e.name.clone(), e);
        }
    }
    Ok(out)
}

struct FsGitProvider {
    ws_root: PathBuf,
    ws_deps: BTreeMap<String, DependencySpec>,
    git: GitCache,
    force_fetch: bool,
    include_dev_deps: bool,
    vendor_index: BTreeMap<String, VendoredEntry>,
    existing_lock: Option<Lockfile>,
    member_by_dir: BTreeMap<PathBuf, (String, TroutManifest)>,
    loaded_dirs: BTreeMap<(String, SemVer, Option<String>), PathBuf>,
    loaded_manifests: BTreeMap<PathBuf, TroutManifest>,
    registry: Option<Arc<dyn RegistryBackend>>,
    registry_pins: BTreeMap<String, (SemVer, RegistryPin)>,
    registry_declared: BTreeMap<(String, SemVer), DeclaredSurface>,
    /// `ResolveOptions::manifest_override`.
    manifest_override: Option<(PathBuf, String)>,
}

impl FsGitProvider {
    /// The text of the manifest at `path`, honoring the manifest override.
    fn manifest_src(&self, path: &Path) -> std::io::Result<String> {
        manifest_src_with(path, self.manifest_override.as_ref())
    }

    /// The version and digests a registry package is pinned to: by its `trout.lock` entry,
    /// or, when the lock has no registry entry for it, by `ResolveOptions.registry_pins`,
    /// else by its `vendor/vendor.toml` entry.
    fn registry_pin(&self, package: &str, registry_id: &str) -> Option<(SemVer, RegistryPin)> {
        let locked = self
            .existing_lock
            .as_ref()
            .and_then(|lf| lf.find_package(package))
            .and_then(|lp| Some((SemVer::parse(&lp.version).ok()?, lp.registry.clone()?)));
        let vendored = || {
            let vend = self.vendor_index.get(package)?;
            Some((vend.version.clone(), vend.registry.clone()?))
        };
        locked
            .or_else(|| self.registry_pins.get(package).cloned())
            .or_else(vendored)
            .filter(|(_, pin)| pin.registry_id == registry_id)
    }

    /// The `vendor/vendor.toml` entry of a path or git package. Registry entries carry no
    /// source copy: their archives are in the vendored feed and go through the registry.
    fn vendored_source(&self, package: &str) -> Option<VendoredEntry> {
        self.vendor_index
            .get(package)
            .filter(|v| v.registry.is_none())
            .cloned()
    }

    /// L0201 when `vendor/vendor.toml` lists registry release `package` `version` with
    /// another pin than `pin`, the one the resolution (and so `trout.lock`) selected.
    fn check_vendored_pin(
        &self,
        package: &str,
        version: &SemVer,
        pin: &RegistryPin,
    ) -> Result<(), ManifestError> {
        let Some(vend) = self.vendor_index.get(package) else {
            return Ok(());
        };
        match &vend.registry {
            Some(vend_pin) if vend.version == *version && vend_pin != pin => Err(ManifestError {
                code: "L0201",
                message: format!(
                    "tampered vendored registry package `{package}` {version}: vendor.toml pins `record_sha256` {} / `archive_sha256` {}, but `trout.lock` and the resolution select {} / {}",
                    vend_pin.record_sha256,
                    vend_pin.archive_sha256,
                    pin.record_sha256,
                    pin.archive_sha256
                ),
            }),
            _ => Ok(()),
        }
    }

    fn registry_backend(&self, package: &str) -> Result<Arc<dyn RegistryBackend>, ManifestError> {
        self.registry.clone().ok_or_else(|| no_registry(package))
    }

    fn load_manifest_at(&mut self, dir: &Path) -> Result<TroutManifest, ManifestError> {
        let canon = dir.canonicalize().map_err(|e| ManifestError {
            code: "E0148",
            message: format!("failed locating package `{}`: {e}", dir.display()),
        })?;
        if let Some(m) = self.loaded_manifests.get(&canon) {
            return Ok(m.clone());
        }
        let src = self
            .manifest_src(&canon.join("trout.toml"))
            .map_err(|e| ManifestError {
                code: "E0148",
                message: format!("failed reading `{}/trout.toml`: {e}", canon.display()),
            })?;
        let m = TroutManifest::parse_toml(&src)?;
        validate_no_build_scripts(&canon, &m.package_name)?;
        self.loaded_manifests.insert(canon, m.clone());
        Ok(m)
    }

    fn build_candidate_from_dir(
        &mut self,
        expected_pkg: &str,
        dir: &Path,
        source_key: String,
        rev: Option<String>,
        tag: Option<String>,
    ) -> Result<CandidateRelease, ManifestError> {
        let canon = dir.canonicalize().map_err(|e| ManifestError {
            code: "E0148",
            message: format!("failed locating `{}`: {e}", dir.display()),
        })?;
        let manifest = self.load_manifest_at(&canon)?;
        let pkg_name = if manifest.has_package {
            manifest.package_name.clone()
        } else {
            expected_pkg.to_string()
        };
        let version = SemVer::parse(&manifest.version).map_err(|e| ManifestError {
            code: "E0149",
            message: format!("invalid version in `{}/trout.toml`: {e}", canon.display()),
        })?;
        self.loaded_dirs.insert(
            (pkg_name.clone(), version.clone(), rev.clone()),
            canon.clone(),
        );

        let ws_root = self.ws_root.clone();
        let ws_deps = self.ws_deps.clone();
        let include_dev = self.include_dev_deps && self.member_by_dir.contains_key(&canon);
        let deps = collect_dep_edges(&manifest, &canon, &ws_root, &ws_deps, include_dev, self)?;

        Ok(CandidateRelease {
            package: pkg_name,
            version,
            source_key,
            rev,
            tag,
            registry: None,
            deps,
        })
    }
}

impl PackageProvider for FsGitProvider {
    fn available_releases(
        &mut self,
        package: &str,
        source_key: &str,
    ) -> Result<Vec<CandidateRelease>, ManifestError> {
        // Check vendored copy first (100% offline reproducible!)
        if let Some(vend) = self.vendored_source(package) {
            let cand = self.build_candidate_from_dir(
                package,
                &vend.dir,
                source_key.to_string(),
                vend.rev.clone(),
                None,
            )?;
            return Ok(vec![cand]);
        }

        let Some(url) = source_key.strip_prefix("git+") else {
            return Err(ManifestError {
                code: "E0161",
                message: format!("unsupported source `{source_key}` for package `{package}`"),
            });
        };

        let tags = self.git.list_semver_tags(url, self.force_fetch)?;
        let mut out = Vec::new();
        for (_ver, tag, commit) in tags {
            let checkout = self.git.checkout_commit(url, &commit)?;
            let cand = self.build_candidate_from_dir(
                package,
                &checkout,
                source_key.to_string(),
                Some(commit),
                Some(tag),
            )?;
            out.push(cand);
        }
        Ok(out)
    }

    fn resolve_exact_rev(
        &mut self,
        package: &str,
        source_key: &str,
        rev: &str,
    ) -> Result<CandidateRelease, ManifestError> {
        if let Some(vend) = self.vendored_source(package)
            && (vend
                .rev
                .as_deref()
                .is_some_and(|vr| vr == rev || vr.starts_with(rev))
                || vend.source == source_key)
        {
            return self.build_candidate_from_dir(
                package,
                &vend.dir,
                source_key.to_string(),
                vend.rev.clone().or_else(|| Some(rev.to_string())),
                None,
            );
        }
        let Some(url) = source_key.strip_prefix("git+") else {
            return Err(ManifestError {
                code: "E0161",
                message: format!("expected git source for rev `{rev}`, got `{source_key}`"),
            });
        };
        let full_commit = self.git.resolve_commit(url, rev, self.force_fetch)?;
        let checkout = self.git.checkout_commit(url, &full_commit)?;
        self.build_candidate_from_dir(
            package,
            &checkout,
            source_key.to_string(),
            Some(full_commit),
            None,
        )
    }

    fn resolve_path(
        &mut self,
        package: &str,
        canonical_dir: &str,
    ) -> Result<CandidateRelease, ManifestError> {
        if let Some(vend) = self.vendored_source(package)
            && !Path::new(canonical_dir).exists()
        {
            return self.build_candidate_from_dir(
                package,
                &vend.dir,
                format!("path:{canonical_dir}"),
                None,
                None,
            );
        }
        let dir = PathBuf::from(canonical_dir);
        self.build_candidate_from_dir(package, &dir, format!("path:{canonical_dir}"), None, None)
    }

    fn registry_versions(
        &mut self,
        package: &str,
        registry_id: &str,
    ) -> Result<Vec<RegistryVersion>, ManifestError> {
        self.registry_backend(package)?
            .versions(registry_id, package)
    }

    fn locked_registry_version(&mut self, package: &str, registry_id: &str) -> Option<SemVer> {
        self.registry_pin(package, registry_id)
            .map(|(version, _)| version)
    }

    fn resolve_registry(
        &mut self,
        package: &str,
        registry_id: &str,
        version: &SemVer,
    ) -> Result<CandidateRelease, ManifestError> {
        let backend = self.registry_backend(package)?;
        let locked_pin = self
            .registry_pin(package, registry_id)
            .filter(|(v, _)| v == version)
            .map(|(_, pin)| pin);
        let release = backend.release(registry_id, package, version, locked_pin.as_ref())?;
        let source_key = format!("registry+{registry_id}");
        let deps = release
            .deps
            .into_iter()
            .map(|(dep, version_req)| MvsEdge {
                package: dep,
                source_key: source_key.clone(),
                pin: PinKind::Registry {
                    registry_id: registry_id.to_string(),
                    version_req,
                },
            })
            .collect();
        self.registry_declared
            .insert((package.to_string(), version.clone()), release.declared);
        Ok(CandidateRelease {
            package: package.to_string(),
            version: version.clone(),
            source_key,
            rev: None,
            tag: None,
            registry: Some(release.pin),
            deps,
        })
    }
}

/// Merges a `workspace = true` dependency with its `[workspace.dependencies]` entry;
/// other dependencies are returned unchanged.
pub fn resolve_workspace_dep_spec(
    spec: &DependencySpec,
    ws_deps: &BTreeMap<String, DependencySpec>,
) -> Result<DependencySpec, ManifestError> {
    if spec.source == DependencySource::Workspace {
        // The member's alias is the lookup key; failing that, its `package` value is.
        let (base, via_package_key) = match ws_deps.get(&spec.alias) {
            Some(b) => (b, false),
            None => match spec.package.as_deref().and_then(|p| ws_deps.get(p)) {
                Some(b) => (b, true),
                None => {
                    return Err(ManifestError {
                        code: "E0149",
                        message: format!(
                            "dependency `{}` specifies `workspace = true` but is not defined in `[workspace.dependencies]`",
                            spec.alias
                        ),
                    });
                }
            },
        };
        let mut merged = base.clone();
        merged.alias = spec.alias.clone();
        // Found under another key: keep the name the entry targets, not the member's alias.
        // Found under the alias: `base.package` (possibly `None`) is kept as is.
        if via_package_key {
            merged.package = Some(base.target_package_name().to_string());
        } else if let Some(member_pkg) = &spec.package {
            let identified_by_path =
                base.package.is_none() && matches!(base.source, DependencySource::Path(_));
            if identified_by_path {
                // The entry is the package its path declares; `collect_dep_edges` checks the
                // member's name against it once that manifest is loaded.
                merged.package = Some(member_pkg.clone());
            } else if member_pkg != base.target_package_name() {
                return Err(ManifestError {
                    code: "E0149",
                    message: format!(
                        "dependency `{}` asks for package `{member_pkg}` but its `[workspace.dependencies]` entry is package `{}`",
                        spec.alias,
                        base.target_package_name()
                    ),
                });
            }
        }
        if spec.version.is_some() {
            merged.version = spec.version.clone();
        }
        if !spec.allow_effects.is_empty() {
            merged.allow_effects = spec.allow_effects.clone();
        }
        Ok(merged)
    } else {
        Ok(spec.clone())
    }
}

fn collect_dep_edges(
    manifest: &TroutManifest,
    declaring_dir: &Path,
    ws_root: &Path,
    ws_deps: &BTreeMap<String, DependencySpec>,
    include_dev_deps: bool,
    provider: &mut FsGitProvider,
) -> Result<Vec<MvsEdge>, ManifestError> {
    let mut specs: Vec<DependencySpec> = manifest.dependencies.values().cloned().collect();
    if include_dev_deps {
        specs.extend(manifest.dev_dependencies.values().cloned());
    }
    let mut edges = Vec::new();
    for raw_spec in specs {
        let from_ws = raw_spec.source == DependencySource::Workspace;
        let spec = resolve_workspace_dep_spec(&raw_spec, ws_deps)?;
        let base_dir = if from_ws { ws_root } else { declaring_dir };
        let version_req = match &spec.version {
            Some(v) => Some(VersionReq::parse(v).map_err(|e| ManifestError {
                code: "E0149",
                message: e,
            })?),
            None => None,
        };
        let target_name = spec.target_package_name().to_string();

        match &spec.source {
            DependencySource::Path(rel) => {
                // If vendored and original path is absent (air-gapped vendor build), resolve via vendor dir
                let raw_path = base_dir.join(rel);
                let canon_dir = if raw_path.exists() {
                    raw_path.canonicalize().map_err(|e| ManifestError {
                        code: "E0150",
                        message: format!(
                            "failed resolving path dependency `{}` at `{}`: {e}",
                            spec.alias,
                            raw_path.display()
                        ),
                    })?
                } else if let Some(vend) = provider.vendored_source(&target_name) {
                    vend.dir.canonicalize().map_err(|e| ManifestError {
                        code: "E0150",
                        message: format!("failed resolving vendored `{target_name}`: {e}"),
                    })?
                } else {
                    return Err(ManifestError {
                        code: "E0150",
                        message: format!(
                            "path dependency `{}` not found at `{}`",
                            spec.alias,
                            raw_path.display()
                        ),
                    });
                };
                let dep_manifest = provider.load_manifest_at(&canon_dir)?;
                if from_ws
                    && dep_manifest.has_package
                    && let Some(want) = &spec.package
                    && *want != dep_manifest.package_name
                {
                    return Err(ManifestError {
                        code: "E0149",
                        message: format!(
                            "dependency `{}` asks for package `{want}` but its `[workspace.dependencies]` entry is package `{}` (declared at `{}`)",
                            spec.alias,
                            dep_manifest.package_name,
                            canon_dir.display()
                        ),
                    });
                }
                let pkg_name = if dep_manifest.has_package {
                    dep_manifest.package_name
                } else {
                    target_name
                };
                edges.push(MvsEdge {
                    package: pkg_name,
                    source_key: format!("path:{}", canon_dir.display()),
                    pin: PinKind::Path {
                        canonical_dir: canon_dir.display().to_string(),
                        version_req,
                    },
                });
            }
            DependencySource::Git { url, rev, tag } => {
                let source_key = format!("git+{url}");
                // Check if vendored first
                if let Some(vend) = provider.vendored_source(&target_name) {
                    let pin = if let Some(r) = rev.as_ref().or(vend.rev.as_ref()) {
                        PinKind::ExactRev {
                            rev: r.clone(),
                            version_req,
                        }
                    } else {
                        PinKind::MinVersion(version_req.unwrap_or_else(|| VersionReq {
                            kind: crate::pkg::semver::VersionReqKind::CompatibleMin,
                            min: vend.version.clone(),
                        }))
                    };
                    edges.push(MvsEdge {
                        package: vend.name,
                        source_key,
                        pin,
                    });
                    continue;
                }

                if let Some(r) = rev {
                    // Commit-pinned git dependency
                    let full_sha = provider.git.resolve_commit(url, r, provider.force_fetch)?;
                    let checkout = provider.git.checkout_commit(url, &full_sha)?;
                    let dep_manifest = provider.load_manifest_at(&checkout)?;
                    let pkg_name = if dep_manifest.has_package {
                        dep_manifest.package_name
                    } else {
                        target_name
                    };
                    edges.push(MvsEdge {
                        package: pkg_name,
                        source_key,
                        pin: PinKind::ExactRev {
                            rev: full_sha,
                            version_req,
                        },
                    });
                } else if let Some(t) = tag {
                    if let Ok(tag_ver) = SemVer::parse(t) {
                        // SemVer tag participates cleanly in Go-style MVS!
                        let req = match version_req {
                            Some(vr) if vr.min > tag_ver => vr,
                            _ => VersionReq {
                                kind: crate::pkg::semver::VersionReqKind::CompatibleMin,
                                min: tag_ver,
                            },
                        };
                        // Determine actual package name from this tag's checkout (or lockfile if offline)
                        let pkg_name =
                            resolve_git_pkg_name_for_tag(provider, url, t, &target_name)?;
                        edges.push(MvsEdge {
                            package: pkg_name,
                            source_key,
                            pin: PinKind::MinVersion(req),
                        });
                    } else {
                        // Non-SemVer tag: resolve to exact commit SHA
                        let full_sha = provider.git.resolve_commit(url, t, provider.force_fetch)?;
                        let checkout = provider.git.checkout_commit(url, &full_sha)?;
                        let dep_manifest = provider.load_manifest_at(&checkout)?;
                        let pkg_name = if dep_manifest.has_package {
                            dep_manifest.package_name
                        } else {
                            target_name
                        };
                        edges.push(MvsEdge {
                            package: pkg_name,
                            source_key,
                            pin: PinKind::ExactRev {
                                rev: full_sha,
                                version_req,
                            },
                        });
                    }
                } else if let Some(req) = version_req {
                    edges.push(MvsEdge {
                        package: target_name,
                        source_key,
                        pin: PinKind::MinVersion(req),
                    });
                } else {
                    return Err(ManifestError {
                        code: "E0160",
                        message: format!(
                            "git dependency `{}` must pin `rev`, `tag`, or SemVer `version`",
                            spec.alias
                        ),
                    });
                }
            }
            DependencySource::Registry { registry_id } => {
                // The registry backend serves it: a vendored release (vendor.toml pin plus
                // the vendored feed) goes through it like any other; else E0161.
                if let Some(vend) = provider.vendor_index.get(&target_name)
                    && vend.registry.as_ref().map(|p| &p.registry_id) != Some(registry_id)
                {
                    return Err(ManifestError {
                        code: "E0149",
                        message: format!(
                            "registry dependency `{}` is vendored from source `{}` in vendor/vendor.toml, not from registry `{registry_id}`; re-run `trout vendor`",
                            spec.alias, vend.source
                        ),
                    });
                }
                if provider.registry.is_some() {
                    let Some(version_req) = version_req else {
                        return Err(ManifestError {
                            code: "E0149",
                            message: format!(
                                "registry dependency `{}` requires a `version`",
                                spec.alias
                            ),
                        });
                    };
                    edges.push(MvsEdge {
                        package: target_name,
                        source_key: format!("registry+{registry_id}"),
                        pin: PinKind::Registry {
                            registry_id: registry_id.clone(),
                            version_req,
                        },
                    });
                } else {
                    return Err(ManifestError {
                        code: "E0161",
                        message: format!(
                            "dependency `{}` has no `path` or `git` source (sparse/OCI registries arrive in v0.3)",
                            spec.alias
                        ),
                    });
                }
            }
            DependencySource::Workspace => unreachable!("resolved above"),
        }
    }
    Ok(edges)
}

fn resolve_git_pkg_name_for_tag(
    provider: &mut FsGitProvider,
    url: &str,
    tag: &str,
    fallback: &str,
) -> Result<String, ManifestError> {
    if let Some(lock) = &provider.existing_lock
        && let Some(lp) = lock.find_package(fallback)
        && lp.source.starts_with(&format!("git+{url}#"))
    {
        return Ok(lp.name.clone());
    }
    let sha = provider
        .git
        .resolve_commit(url, tag, provider.force_fetch)?;
    let dir = provider.git.checkout_commit(url, &sha)?;
    let m = provider.load_manifest_at(&dir)?;
    Ok(if m.has_package {
        m.package_name
    } else {
        fallback.to_string()
    })
}

fn resolve_dep_target_name(
    spec: &DependencySpec,
    declaring_dir: &Path,
    ws_root: &Path,
    provider: &FsGitProvider,
) -> String {
    if let Some(p) = &spec.package {
        return p.clone();
    }
    if let DependencySource::Path(rel) = &spec.source {
        let raw = declaring_dir.join(rel);
        if let Ok(canon) = raw.canonicalize()
            && let Some(m) = provider.loaded_manifests.get(&canon)
            && m.has_package
        {
            return m.package_name.clone();
        }
        let ws_raw = ws_root.join(rel);
        if let Ok(canon) = ws_raw.canonicalize()
            && let Some(m) = provider.loaded_manifests.get(&canon)
            && m.has_package
        {
            return m.package_name.clone();
        }
    }
    spec.alias.clone()
}

fn relative_display(base: &Path, target: &Path) -> String {
    if let Ok(rel) = target.strip_prefix(base) {
        let s = rel.to_string_lossy().replace('\\', "/");
        return if s.is_empty() { ".".to_string() } else { s };
    }
    // Compute relative path with `..` when target is sibling of workspace
    let base_comps: Vec<_> = base.components().collect();
    let target_comps: Vec<_> = target.components().collect();
    let common = base_comps
        .iter()
        .zip(&target_comps)
        .take_while(|(a, b)| a == b)
        .count();
    let mut parts = Vec::new();
    for _ in common..base_comps.len() {
        parts.push("..".to_string());
    }
    for c in &target_comps[common..] {
        parts.push(c.as_os_str().to_string_lossy().into_owned());
    }
    if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

/// Verified prebuilt FFI libraries and linker flags for one target triple.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FfiLinkSet {
    /// Archive bytes whose SHA-256 matched their manifest pin.
    pub archives: Vec<Vec<u8>>,
    /// Extra linker arguments (`-framework X`, `-lY`), in manifest order.
    pub args: Vec<String>,
}

impl PackagePolicy {
    /// Collect the `[ffi.<name>.<triple>]` inputs of every package for `triple`.
    /// Archives are read and hash-verified here; a mismatch or an untrusted
    /// package is a hard error, so unverified bytes never reach the linker.
    pub fn resolve_ffi_link(&self, triple: &str) -> Result<FfiLinkSet, String> {
        let mut set = FfiLinkSet::default();
        for pkg in self.packages.values() {
            for lib in &pkg.ffi_libs {
                let Some(t) = lib.targets.get(triple) else {
                    continue;
                };
                if !pkg.trusted_ffi {
                    return Err(format!(
                        "L0102: package `{}` links FFI library `{}` without root `[trust]`",
                        pkg.package, lib.name
                    ));
                }
                if let Some(rel) = &t.archive {
                    let path = pkg.dir.join(rel);
                    let bytes = fs::read(&path).map_err(|e| {
                        format!(
                            "[ffi.{}.{triple}] cannot read archive `{}`: {e}",
                            lib.name,
                            path.display()
                        )
                    })?;
                    let want = t.sha256.as_deref().unwrap_or_default();
                    let got = trout_core::sha256_hex(&bytes);
                    if got != want {
                        return Err(format!(
                            "[ffi.{}.{triple}] archive `{rel}` sha256 mismatch: manifest pins {want}, file is {got}",
                            lib.name
                        ));
                    }
                    set.archives.push(bytes);
                }
                for f in &t.frameworks {
                    set.args.push("-framework".into());
                    set.args.push(f.clone());
                }
                for l in &t.libs {
                    set.args.push(format!("-l{l}"));
                }
            }
        }
        Ok(set)
    }
}
