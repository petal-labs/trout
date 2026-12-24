//! Go-style Minimal Version Selection (MVS) solver for Trout packages.
//!
//! Guarantees deterministic minimum satisfying SemVer selection with zero surprise
//! background upgrades: each package identity resolves to the highest minimum version
//! required anywhere in the reachable dependency graph (never jumping to latest unless
//! explicitly requested by `trout update`).

use crate::manifest::ManifestError;
use crate::pkg::registry::RegistryVersion;
use crate::pkg::semver::{SemVer, VersionReq, VersionReqKind};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinKind {
    /// Minimum compatible SemVer requirement (may be bumped to satisfy a higher minimum).
    MinVersion(VersionReq),
    /// Exact git commit pin (cannot be bumped unless satisfied).
    ExactRev {
        rev: String,
        version_req: Option<VersionReq>,
    },
    /// Path source pinned to a canonical local directory.
    Path {
        canonical_dir: String,
        version_req: Option<VersionReq>,
    },
    /// Minimum compatible SemVer requirement served by a package registry.
    Registry {
        registry_id: String,
        version_req: VersionReq,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MvsEdge {
    pub package: String,
    pub source_key: String,
    pub pin: PinKind,
}

/// Registry digests a resolved registry release is pinned to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryPin {
    pub registry_id: String,
    pub record_sha256: String,
    pub archive_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateRelease {
    pub package: String,
    pub version: SemVer,
    pub source_key: String,
    pub rev: Option<String>,
    pub tag: Option<String>,
    pub registry: Option<RegistryPin>,
    pub deps: Vec<MvsEdge>,
}

/// Abstract provider queried by the MVS fixed-point solver.
pub trait PackageProvider {
    /// Lists all known candidate releases for `(package, source_key)` sorted ascending by version.
    fn available_releases(
        &mut self,
        package: &str,
        source_key: &str,
    ) -> Result<Vec<CandidateRelease>, ManifestError>;

    /// Loads the exact release for a commit-pinned git dependency.
    fn resolve_exact_rev(
        &mut self,
        package: &str,
        source_key: &str,
        rev: &str,
    ) -> Result<CandidateRelease, ManifestError>;

    /// Loads the release at a canonical local path.
    fn resolve_path(
        &mut self,
        package: &str,
        canonical_dir: &str,
    ) -> Result<CandidateRelease, ManifestError>;

    /// Lists every published version of a registry package, with its yank state.
    fn registry_versions(
        &mut self,
        package: &str,
        _registry_id: &str,
    ) -> Result<Vec<RegistryVersion>, ManifestError> {
        Err(no_registry(package))
    }

    /// The version `trout.lock` pins for `package` as an entry of registry `registry_id`.
    /// Only this version stays selectable when yanked.
    fn locked_registry_version(&mut self, _package: &str, _registry_id: &str) -> Option<SemVer> {
        None
    }

    /// Loads the authenticated release of one registry package version.
    fn resolve_registry(
        &mut self,
        package: &str,
        _registry_id: &str,
        _version: &SemVer,
    ) -> Result<CandidateRelease, ManifestError> {
        Err(no_registry(package))
    }
}

/// E0161: a registry package was reached, but nothing serves registries.
pub(crate) fn no_registry(package: &str) -> ManifestError {
    ManifestError {
        code: "E0161",
        message: format!("registry package `{package}` cannot be resolved without a registry"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MvsMode {
    /// Standard Go-style MVS: always pick the minimum satisfying version.
    Minimal,
    /// Explicit `trout update`: advance targeted packages to the highest compatible version.
    UpgradeAll,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MvsResolution {
    /// Selected release per package identity.
    pub selected: BTreeMap<String, CandidateRelease>,
    /// Topological build order (dependencies before dependents).
    pub topo_order: Vec<String>,
}

#[derive(Debug, Clone)]
struct ConstraintState {
    source_key: String,
    /// Packages on the dependency path that first required this one (root first).
    via: Vec<String>,
    selected: CandidateRelease,
    pinned_rev: Option<String>,
    exact_version: Option<SemVer>,
}

/// Resolves the reachable dependency graph using Go-style Minimal Version Selection.
///
/// `locked_versions` optionally supplies previously locked releases (from `trout.lock`)
/// so that existing compatible locks are preserved without unexpected upgrades.
/// `upgrade_targets` (when non-empty) upgrades only the listed packages to their highest
/// SemVer-compatible release while keeping all other packages minimal.
pub fn resolve_mvs<P: PackageProvider>(
    root_edges: &[MvsEdge],
    provider: &mut P,
    mode: MvsMode,
    upgrade_targets: &BTreeSet<String>,
    locked_versions: &BTreeMap<String, (SemVer, Option<String>)>,
) -> Result<MvsResolution, ManifestError> {
    let mut state: BTreeMap<String, ConstraintState> = BTreeMap::new();

    // Seed with root/workspace requirements
    for edge in root_edges {
        let chain = root_edge_chain(edge, &state);
        apply_edge(
            edge,
            &chain,
            &mut state,
            provider,
            mode,
            upgrade_targets,
            locked_versions,
        )?;
    }

    // Fixed-point loop: expand dependencies of all currently selected packages until stable
    let mut iterations = 0usize;
    loop {
        iterations += 1;
        if iterations > 512 {
            return Err(ManifestError {
                code: "E0162",
                message: "MVS dependency resolution exceeded iteration limit (conflicting version constraints)".to_string(),
            });
        }
        let snapshot: Vec<CandidateRelease> = state.values().map(|s| s.selected.clone()).collect();
        let mut changed = false;

        for rel in &snapshot {
            let mut chain = state
                .get(&rel.package)
                .map(|s| s.via.clone())
                .unwrap_or_default();
            chain.push(rel.package.clone());
            for edge in &rel.deps {
                let before = state
                    .get(&edge.package)
                    .map(|s| (s.selected.version.clone(), s.selected.rev.clone()));
                apply_edge(
                    edge,
                    &chain,
                    &mut state,
                    provider,
                    mode,
                    upgrade_targets,
                    locked_versions,
                )?;
                let after = state
                    .get(&edge.package)
                    .map(|s| (s.selected.version.clone(), s.selected.rev.clone()));
                if before != after {
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }

    // Prune unreachable packages (Go 1.17+ pruned module graph)
    let mut reachable = BTreeSet::new();
    let mut stack: Vec<String> = root_edges.iter().map(|e| e.package.clone()).collect();
    while let Some(pkg) = stack.pop() {
        if !reachable.insert(pkg.clone()) {
            continue;
        }
        if let Some(st) = state.get(&pkg) {
            for dep in &st.selected.deps {
                stack.push(dep.package.clone());
            }
        }
    }

    let selected: BTreeMap<String, CandidateRelease> = state
        .into_iter()
        .filter(|(k, _)| reachable.contains(k))
        .map(|(k, v)| (k, v.selected))
        .collect();

    let topo_order = topo_sort(&selected)?;
    Ok(MvsResolution {
        selected,
        topo_order,
    })
}

/// The path from the root to a seeded root edge: a root edge that is also a dependency of an
/// already-seeded package (a member's own dependency) hangs under that package.
fn root_edge_chain(edge: &MvsEdge, state: &BTreeMap<String, ConstraintState>) -> Vec<String> {
    state
        .values()
        .find(|s| s.selected.deps.contains(edge))
        .map(|s| {
            let mut chain = s.via.clone();
            chain.push(s.selected.package.clone());
            chain
        })
        .unwrap_or_default()
}

fn should_upgrade(pkg: &str, mode: MvsMode, upgrade_targets: &BTreeSet<String>) -> bool {
    mode == MvsMode::UpgradeAll || upgrade_targets.contains(pkg)
}

fn apply_edge<P: PackageProvider>(
    edge: &MvsEdge,
    chain: &[String],
    state: &mut BTreeMap<String, ConstraintState>,
    provider: &mut P,
    mode: MvsMode,
    upgrade_targets: &BTreeSet<String>,
    locked_versions: &BTreeMap<String, (SemVer, Option<String>)>,
) -> Result<(), ManifestError> {
    if let Some(existing) = state.get_mut(&edge.package) {
        if existing.source_key != edge.source_key {
            return Err(source_conflict(edge, chain, existing));
        }
        // Root edges are seeded without a path; keep the first real path that reaches them.
        if existing.via.is_empty() {
            existing.via = chain.to_vec();
        }
    }

    let upgrade = should_upgrade(&edge.package, mode, upgrade_targets);

    match &edge.pin {
        PinKind::Path {
            canonical_dir,
            version_req,
        } => {
            let rel = provider.resolve_path(&edge.package, canonical_dir)?;
            if let Some(req) = version_req
                && !req.matches(&rel.version)
            {
                return Err(ManifestError {
                    code: "E0162",
                    message: format!(
                        "path dependency `{}` at `{canonical_dir}` has version {}, which does not satisfy requirement `{req}`",
                        edge.package, rel.version
                    ),
                });
            }
            if let Some(existing) = state.get(&edge.package)
                && existing.selected.version != rel.version
            {
                return Err(ManifestError {
                    code: "E0162",
                    message: format!(
                        "version conflict for package `{}`: {} vs {}",
                        edge.package, existing.selected.version, rel.version
                    ),
                });
            }
            state
                .entry(edge.package.clone())
                .or_insert(ConstraintState {
                    source_key: edge.source_key.clone(),
                    via: chain.to_vec(),
                    selected: rel,
                    pinned_rev: None,
                    exact_version: None,
                });
            Ok(())
        }
        PinKind::ExactRev { rev, version_req } => {
            let rel = provider.resolve_exact_rev(&edge.package, &edge.source_key, rev)?;
            if let Some(req) = version_req
                && !req.matches(&rel.version)
            {
                return Err(ManifestError {
                    code: "E0162",
                    message: format!(
                        "git dependency `{}` at rev `{rev}` has version {}, which does not satisfy `{req}`",
                        edge.package, rel.version
                    ),
                });
            }
            if let Some(existing) = state.get_mut(&edge.package) {
                if let Some(prev_rev) = &existing.pinned_rev
                    && prev_rev != rel.rev.as_deref().unwrap_or(rev)
                {
                    return Err(ManifestError {
                        code: "E0162",
                        message: format!(
                            "conflicting git revision pins for package `{}`: `{prev_rev}` vs `{rev}`",
                            edge.package
                        ),
                    });
                }
                if existing.selected.version > rel.version {
                    return Err(ManifestError {
                        code: "E0162",
                        message: format!(
                            "cannot satisfy package `{}` requirement {} with pinned rev `{rev}` (version {})",
                            edge.package, existing.selected.version, rel.version
                        ),
                    });
                }
                if existing.selected.version.major != rel.version.major {
                    return Err(ManifestError {
                        code: "E0162",
                        message: format!(
                            "incompatible major versions for package `{}`: {} vs {}",
                            edge.package, existing.selected.version, rel.version
                        ),
                    });
                }
                existing.pinned_rev = Some(rel.rev.clone().unwrap_or_else(|| rev.clone()));
                existing.selected = rel;
            } else {
                let pinned = rel.rev.clone().unwrap_or_else(|| rev.clone());
                state.insert(
                    edge.package.clone(),
                    ConstraintState {
                        source_key: edge.source_key.clone(),
                        via: chain.to_vec(),
                        selected: rel,
                        pinned_rev: Some(pinned),
                        exact_version: None,
                    },
                );
            }
            Ok(())
        }
        PinKind::MinVersion(req)
        | PinKind::Registry {
            version_req: req, ..
        } => {
            let registry_id = match &edge.pin {
                PinKind::Registry { registry_id, .. } => Some(registry_id.as_str()),
                _ => None,
            };
            if let Some(existing) = state.get_mut(&edge.package) {
                // Verify major compatibility
                if existing.selected.version.major != req.min.major {
                    return Err(ManifestError {
                        code: "E0162",
                        message: format!(
                            "incompatible major versions for package `{}`: {} vs required `{req}`",
                            edge.package, existing.selected.version
                        ),
                    });
                }
                if req.kind == VersionReqKind::Exact {
                    if let Some(prev_exact) = &existing.exact_version
                        && prev_exact != &req.min
                    {
                        return Err(ManifestError {
                            code: "E0162",
                            message: format!(
                                "conflicting exact version pins for `{}`: ={prev_exact} vs ={}",
                                edge.package, req.min
                            ),
                        });
                    }
                    if existing.selected.version > req.min {
                        return Err(ManifestError {
                            code: "E0162",
                            message: format!(
                                "exact pin `{}` ={} conflicts with required version {}",
                                edge.package, req.min, existing.selected.version
                            ),
                        });
                    }
                    existing.exact_version = Some(req.min.clone());
                }
                if let Some(exact) = &existing.exact_version
                    && req.min > *exact
                {
                    return Err(ManifestError {
                        code: "E0162",
                        message: format!(
                            "requirement `{}` {req} exceeds exact pin ={exact}",
                            edge.package
                        ),
                    });
                }
                if existing.selected.version >= req.min {
                    return Ok(());
                }
                if let Some(pinned_rev) = &existing.pinned_rev {
                    return Err(ManifestError {
                        code: "E0162",
                        message: format!(
                            "requirement `{}` {req} exceeds pinned revision `{pinned_rev}` (version {})",
                            edge.package, existing.selected.version
                        ),
                    });
                }
                let chosen = pick_release(
                    &edge.package,
                    &edge.source_key,
                    registry_id,
                    req,
                    upgrade,
                    locked_versions,
                    provider,
                )?;
                existing.selected = chosen;
                return Ok(());
            }

            let chosen = pick_release(
                &edge.package,
                &edge.source_key,
                registry_id,
                req,
                upgrade,
                locked_versions,
                provider,
            )?;
            state.insert(
                edge.package.clone(),
                ConstraintState {
                    source_key: edge.source_key.clone(),
                    via: chain.to_vec(),
                    selected: chosen,
                    pinned_rev: None,
                    exact_version: (req.kind == VersionReqKind::Exact).then(|| req.min.clone()),
                },
            );
            Ok(())
        }
    }
}

/// E0174 when either side is a registry source; otherwise the generic E0162.
fn source_conflict(edge: &MvsEdge, chain: &[String], existing: &ConstraintState) -> ManifestError {
    let registry_involved =
        is_registry_source(&existing.source_key) || is_registry_source(&edge.source_key);
    if !registry_involved {
        return ManifestError {
            code: "E0162",
            message: format!(
                "conflicting sources for package `{}`: `{}` vs `{}`",
                edge.package, existing.source_key, edge.source_key
            ),
        };
    }
    let describe = |source_key: &str, via: &[String]| {
        let source = match source_key.strip_prefix("registry+") {
            Some(id) => format!("registry `{id}`"),
            None => format!("`{source_key}`"),
        };
        let path: Vec<&str> = via
            .iter()
            .map(String::as_str)
            .chain([edge.package.as_str()])
            .collect();
        format!("{source} via `{}`", path.join(" -> "))
    };
    ManifestError {
        code: "E0174",
        message: format!(
            "package `{}` is required from two sources: {} and {}; one name must resolve to one package",
            edge.package,
            describe(&existing.source_key, &existing.via),
            describe(&edge.source_key, chain)
        ),
    }
}

fn is_registry_source(source_key: &str) -> bool {
    source_key.starts_with("registry+")
}

fn pick_release<P: PackageProvider>(
    package: &str,
    source_key: &str,
    registry_id: Option<&str>,
    req: &VersionReq,
    upgrade: bool,
    locked_versions: &BTreeMap<String, (SemVer, Option<String>)>,
    provider: &mut P,
) -> Result<CandidateRelease, ManifestError> {
    if let Some(registry_id) = registry_id {
        return pick_registry_release(package, registry_id, req, upgrade, provider);
    }
    let mut releases = provider.available_releases(package, source_key)?;
    releases.sort_by(|a, b| a.version.cmp(&b.version));
    let matching: Vec<CandidateRelease> = releases
        .into_iter()
        .filter(|r| req.matches(&r.version))
        .collect();
    if matching.is_empty() {
        return Err(ManifestError {
            code: "E0162",
            message: format!(
                "no release of package `{package}` from `{source_key}` satisfies version `{req}`"
            ),
        });
    }
    if upgrade {
        // Explicit `trout update`: pick the highest SemVer-compatible release.
        return Ok(matching.into_iter().last().unwrap());
    }
    // If an existing lockfile pins a compatible version satisfying `req`, preserve it.
    if let Some((locked_ver, locked_rev)) = locked_versions.get(package)
        && req.matches(locked_ver)
        && let Some(found) = matching.iter().find(|r| {
            &r.version == locked_ver
                && (locked_rev.is_none() || r.rev.as_deref() == locked_rev.as_deref())
        })
    {
        return Ok(found.clone());
    }
    // Go-style Minimal Version Selection: pick the MINIMUM satisfying release!
    Ok(matching.into_iter().next().unwrap())
}

/// Picks a registry version from the published list, then loads only that release.
///
/// Selectable versions are the non-yanked ones plus the version a registry lock entry pins,
/// even when yanked. A path or git lock entry of the same name never counts. Outside an
/// upgrade, a pinned version that satisfies `req` is loaded without listing versions.
fn pick_registry_release<P: PackageProvider>(
    package: &str,
    registry_id: &str,
    req: &VersionReq,
    upgrade: bool,
    provider: &mut P,
) -> Result<CandidateRelease, ManifestError> {
    let locked = provider.locked_registry_version(package, registry_id);
    // A lock pin that satisfies the requirement is kept without reading the version list:
    // the backend authenticates it against its locked digests, and a locked build then
    // needs no fresh mutable metadata.
    if !upgrade && let Some(pinned) = locked.as_ref().filter(|v| req.matches(v)) {
        return provider.resolve_registry(package, registry_id, pinned);
    }
    let locked = locked.as_ref();
    let mut matching: Vec<RegistryVersion> = provider
        .registry_versions(package, registry_id)?
        .into_iter()
        .filter(|v| req.matches(&v.version))
        .collect();
    matching.sort_by(|a, b| a.version.cmp(&b.version));
    let selectable: Vec<&SemVer> = matching
        .iter()
        .filter(|v| !v.yanked || Some(&v.version) == locked)
        .map(|v| &v.version)
        .collect();
    let chosen: Option<&SemVer> = if upgrade {
        selectable.last().copied()
    } else if let Some(locked) = locked.filter(|l| selectable.contains(l)) {
        Some(locked)
    } else {
        selectable.first().copied()
    };
    let Some(chosen) = chosen.cloned() else {
        if !matching.is_empty() {
            let shown = match req.kind {
                VersionReqKind::CompatibleMin => format!("^{}", req.min),
                VersionReqKind::Exact => format!("={}", req.min),
            };
            return Err(ManifestError {
                code: "E0173",
                message: format!(
                    "only yanked versions of {package} match {shown} in registry `{registry_id}`; yanked versions are kept only for an existing lock"
                ),
            });
        }
        return Err(ManifestError {
            code: "E0162",
            message: format!(
                "no release of package `{package}` from registry `{registry_id}` satisfies version `{req}`"
            ),
        });
    };
    provider.resolve_registry(package, registry_id, &chosen)
}

fn topo_sort(selected: &BTreeMap<String, CandidateRelease>) -> Result<Vec<String>, ManifestError> {
    let mut visited = BTreeSet::new();
    let mut visiting = Vec::new();
    let mut order = Vec::new();

    for name in selected.keys() {
        visit_topo(name, selected, &mut visited, &mut visiting, &mut order)?;
    }
    Ok(order)
}

fn visit_topo(
    name: &str,
    selected: &BTreeMap<String, CandidateRelease>,
    visited: &mut BTreeSet<String>,
    visiting: &mut Vec<String>,
    order: &mut Vec<String>,
) -> Result<(), ManifestError> {
    if visited.contains(name) {
        return Ok(());
    }
    if let Some(pos) = visiting.iter().position(|n| n == name) {
        let mut chain: Vec<String> = visiting[pos..].to_vec();
        chain.push(name.to_string());
        return Err(ManifestError {
            code: "E0151",
            message: format!("cyclic package dependency detected: {}", chain.join(" -> ")),
        });
    }
    visiting.push(name.to_string());
    if let Some(rel) = selected.get(name) {
        let mut dep_names: Vec<&str> = rel.deps.iter().map(|d| d.package.as_str()).collect();
        dep_names.sort();
        dep_names.dedup();
        for dep in dep_names {
            if selected.contains_key(dep) {
                visit_topo(dep, selected, visited, visiting, order)?;
            }
        }
    }
    visiting.pop();
    visited.insert(name.to_string());
    order.push(name.to_string());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockProvider {
        releases: BTreeMap<(String, String), Vec<CandidateRelease>>,
    }

    impl MockProvider {
        fn new() -> Self {
            Self {
                releases: BTreeMap::new(),
            }
        }

        fn add(&mut self, pkg: &str, ver: &str, deps: Vec<MvsEdge>) {
            let src = format!("git+https://example.com/{pkg}");
            self.releases
                .entry((pkg.to_string(), src.clone()))
                .or_default()
                .push(CandidateRelease {
                    package: pkg.to_string(),
                    version: SemVer::parse(ver).unwrap(),
                    source_key: src,
                    rev: Some(format!("rev_{pkg}_{ver}")),
                    tag: Some(format!("v{ver}")),
                    registry: None,
                    deps,
                });
        }
    }

    impl PackageProvider for MockProvider {
        fn available_releases(
            &mut self,
            package: &str,
            source_key: &str,
        ) -> Result<Vec<CandidateRelease>, ManifestError> {
            Ok(self
                .releases
                .get(&(package.to_string(), source_key.to_string()))
                .cloned()
                .unwrap_or_default())
        }

        fn resolve_exact_rev(
            &mut self,
            package: &str,
            source_key: &str,
            rev: &str,
        ) -> Result<CandidateRelease, ManifestError> {
            self.available_releases(package, source_key)?
                .into_iter()
                .find(|r| r.rev.as_deref() == Some(rev))
                .ok_or_else(|| ManifestError {
                    code: "E0162",
                    message: format!("unknown rev `{rev}`"),
                })
        }

        fn resolve_path(
            &mut self,
            package: &str,
            canonical_dir: &str,
        ) -> Result<CandidateRelease, ManifestError> {
            self.available_releases(package, canonical_dir)?
                .into_iter()
                .next()
                .ok_or_else(|| ManifestError {
                    code: "E0162",
                    message: format!("unknown path `{canonical_dir}`"),
                })
        }
    }

    fn min_edge(pkg: &str, ver: &str) -> MvsEdge {
        MvsEdge {
            package: pkg.to_string(),
            source_key: format!("git+https://example.com/{pkg}"),
            pin: PinKind::MinVersion(VersionReq::parse(ver).unwrap()),
        }
    }

    #[test]
    fn mvs_selects_highest_minimum_never_jumping_to_latest_and_upgrades_only_on_update() {
        let mut p = MockProvider::new();
        // `shared` has 1.1.0, 1.2.0, 1.5.0, 2.0.0
        p.add("shared", "1.1.0", vec![]);
        p.add("shared", "1.2.0", vec![min_edge("leaf", "0.2.0")]);
        p.add("shared", "1.5.0", vec![min_edge("leaf", "0.2.0")]);
        p.add("shared", "2.0.0", vec![]);
        p.add("leaf", "0.1.0", vec![]);
        p.add("leaf", "0.2.0", vec![]);
        p.add("leaf", "0.4.0", vec![]);
        p.add("a", "1.0.0", vec![min_edge("shared", "1.1.0")]);
        p.add("b", "1.0.0", vec![min_edge("shared", "1.2.0")]);

        let root = vec![min_edge("a", "1.0.0"), min_edge("b", "1.0.0")];
        let res = resolve_mvs(
            &root,
            &mut p,
            MvsMode::Minimal,
            &BTreeSet::new(),
            &BTreeMap::new(),
        )
        .unwrap();

        // Must pick 1.2.0 (NOT 1.5.0!) and leaf 0.2.0 (NOT 0.4.0!)
        assert_eq!(res.selected["shared"].version.to_string(), "1.2.0");
        assert_eq!(res.selected["leaf"].version.to_string(), "0.2.0");
        let leaf_pos = res.topo_order.iter().position(|x| x == "leaf").unwrap();
        let shared_pos = res.topo_order.iter().position(|x| x == "shared").unwrap();
        let a_pos = res.topo_order.iter().position(|x| x == "a").unwrap();
        assert!(leaf_pos < shared_pos && shared_pos < a_pos);

        // Explicit targeted upgrade of `shared` advances to 1.5.0 (not breaking 2.0.0!)
        let targets = BTreeSet::from(["shared".to_string()]);
        let upgraded =
            resolve_mvs(&root, &mut p, MvsMode::Minimal, &targets, &BTreeMap::new()).unwrap();
        assert_eq!(upgraded.selected["shared"].version.to_string(), "1.5.0");
        assert_eq!(upgraded.selected["leaf"].version.to_string(), "0.2.0");

        // UpgradeAll advances both `shared` (1.5.0) and `leaf` (0.4.0) within compatible major
        let all_up = resolve_mvs(
            &root,
            &mut p,
            MvsMode::UpgradeAll,
            &BTreeSet::new(),
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(all_up.selected["shared"].version.to_string(), "1.5.0");
        assert_eq!(all_up.selected["leaf"].version.to_string(), "0.4.0");

        // Preserves existing lock (1.5.0) on subsequent minimal resolve
        let mut locked = BTreeMap::new();
        locked.insert(
            "shared".to_string(),
            (
                SemVer::parse("1.5.0").unwrap(),
                Some("rev_shared_1.5.0".to_string()),
            ),
        );
        let preserved =
            resolve_mvs(&root, &mut p, MvsMode::Minimal, &BTreeSet::new(), &locked).unwrap();
        assert_eq!(preserved.selected["shared"].version.to_string(), "1.5.0");
    }

    #[test]
    fn mvs_detects_major_conflicts_exact_pin_conflicts_rev_conflicts_and_cycles() {
        let mut p = MockProvider::new();
        p.add("x", "1.0.0", vec![]);
        p.add("x", "1.2.0", vec![]);
        p.add("x", "2.0.0", vec![]);
        p.add("cyc_a", "1.0.0", vec![min_edge("cyc_b", "1.0.0")]);
        p.add("cyc_b", "1.0.0", vec![min_edge("cyc_a", "1.0.0")]);

        // Major conflict
        let err = resolve_mvs(
            &[min_edge("x", "1.0.0"), min_edge("x", "2.0.0")],
            &mut p,
            MvsMode::Minimal,
            &BTreeSet::new(),
            &BTreeMap::new(),
        )
        .unwrap_err();
        assert_eq!(err.code, "E0162");

        // Exact pin conflict
        let err2 = resolve_mvs(
            &[min_edge("x", "=1.0.0"), min_edge("x", "1.2.0")],
            &mut p,
            MvsMode::Minimal,
            &BTreeSet::new(),
            &BTreeMap::new(),
        )
        .unwrap_err();
        assert_eq!(err2.code, "E0162");

        // Rev pin conflict
        let rev1 = MvsEdge {
            package: "x".into(),
            source_key: "git+https://example.com/x".into(),
            pin: PinKind::ExactRev {
                rev: "rev_x_1.0.0".into(),
                version_req: None,
            },
        };
        let rev2 = MvsEdge {
            package: "x".into(),
            source_key: "git+https://example.com/x".into(),
            pin: PinKind::ExactRev {
                rev: "rev_x_1.2.0".into(),
                version_req: None,
            },
        };
        let err3 = resolve_mvs(
            &[rev1, rev2],
            &mut p,
            MvsMode::Minimal,
            &BTreeSet::new(),
            &BTreeMap::new(),
        )
        .unwrap_err();
        assert_eq!(err3.code, "E0162");

        // Cycle detection
        let cyc = resolve_mvs(
            &[min_edge("cyc_a", "1.0.0")],
            &mut p,
            MvsMode::Minimal,
            &BTreeSet::new(),
            &BTreeMap::new(),
        )
        .unwrap_err();
        assert_eq!(cyc.code, "E0151");

        // Conflicting sources for same package identity
        let src_conflict = MvsEdge {
            package: "x".into(),
            source_key: "git+https://other.invalid/x".into(),
            pin: PinKind::MinVersion(VersionReq::parse("1.0.0").unwrap()),
        };
        assert_eq!(
            resolve_mvs(
                &[min_edge("x", "1.0.0"), src_conflict],
                &mut p,
                MvsMode::Minimal,
                &BTreeSet::new(),
                &BTreeMap::new(),
            )
            .unwrap_err()
            .code,
            "E0162"
        );

        // Exact rev + incompatible higher min version & incompatible exact rev version req
        let rev_lo = MvsEdge {
            package: "x".into(),
            source_key: "git+https://example.com/x".into(),
            pin: PinKind::ExactRev {
                rev: "rev_x_1.0.0".into(),
                version_req: None,
            },
        };
        assert_eq!(
            resolve_mvs(
                &[rev_lo.clone(), min_edge("x", "1.2.0")],
                &mut p,
                MvsMode::Minimal,
                &BTreeSet::new(),
                &BTreeMap::new(),
            )
            .unwrap_err()
            .code,
            "E0162"
        );
        assert_eq!(
            resolve_mvs(
                &[min_edge("x", "1.2.0"), rev_lo],
                &mut p,
                MvsMode::Minimal,
                &BTreeSet::new(),
                &BTreeMap::new(),
            )
            .unwrap_err()
            .code,
            "E0162"
        );
        // Exact pin conflicting with higher existing selection, or two conflicting exact pins
        assert_eq!(
            resolve_mvs(
                &[min_edge("x", "1.2.0"), min_edge("x", "=1.0.0")],
                &mut p,
                MvsMode::Minimal,
                &BTreeSet::new(),
                &BTreeMap::new(),
            )
            .unwrap_err()
            .code,
            "E0162"
        );
        assert_eq!(
            resolve_mvs(
                &[min_edge("x", "=1.0.0"), min_edge("x", "=1.2.0")],
                &mut p,
                MvsMode::Minimal,
                &BTreeSet::new(),
                &BTreeMap::new(),
            )
            .unwrap_err()
            .code,
            "E0162"
        );
        // No release satisfies requirement
        assert_eq!(
            resolve_mvs(
                &[min_edge("x", "3.0.0")],
                &mut p,
                MvsMode::Minimal,
                &BTreeSet::new(),
                &BTreeMap::new(),
            )
            .unwrap_err()
            .code,
            "E0162"
        );
        // Path version mismatch
        let mut p2 = MockProvider::new();
        p2.releases.insert(
            ("loc".into(), "/loc".into()),
            vec![CandidateRelease {
                package: "loc".into(),
                version: SemVer::parse("0.1.0").unwrap(),
                source_key: "path:/loc".into(),
                rev: None,
                tag: None,
                registry: None,
                deps: vec![],
            }],
        );
        let path_bad = MvsEdge {
            package: "loc".into(),
            source_key: "path:/loc".into(),
            pin: PinKind::Path {
                canonical_dir: "/loc".into(),
                version_req: Some(VersionReq::parse("0.2.0").unwrap()),
            },
        };
        assert_eq!(
            resolve_mvs(
                &[path_bad],
                &mut p2,
                MvsMode::Minimal,
                &BTreeSet::new(),
                &BTreeMap::new(),
            )
            .unwrap_err()
            .code,
            "E0162"
        );
    }
}
