//! Staging for `trout publish`: which files ship, the publishable `trout.toml`, the
//! deterministic archive, and the unsigned release record.
//!
//! Only an allowlist ships: the rewritten `trout.toml`, every `.tr` file covered by the
//! source-tree hash, and top-level `README*`, `LICENSE*`, `NOTICE*` and `CHANGELOG*` files.
//! Everything else is excluded by construction, so credentials and build output never ship.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use trout_check::manifest::{DependencySource, DependencySpec, TroutManifest};
use trout_check::pkg::edit::upsert_dependency_in_toml;
use trout_check::pkg::semver::{SemVer, VersionReq};
use trout_check::pkg::source::validate_no_build_scripts;
use trout_check::pkg::workspace::{find_enclosing_workspace, resolve_workspace_dep_spec};

use crate::archive::{ArchiveEntry, write_tar};
use crate::error::{ErrorKind, Result, err};
use crate::model::{Blob, Dependency, ProofCounts, ReleaseRecord};
use crate::name::PackageName;

/// The registry every published release and dependency belongs to.
pub use trout_check::manifest::PUBLIC_REGISTRY_ID;

const MANIFEST: &str = "trout.toml";

/// Top-level file name prefixes that ship alongside the sources.
const DOC_PREFIXES: &[&str] = &["README", "LICENSE", "NOTICE", "CHANGELOG"];

/// Names skipped by the source-tree hash walk (and therefore never shipped as sources).
const TREE_EXCLUDED: &[&str] = &[
    ".git",
    "target",
    ".trout-cache",
    "vendor",
    "proofs",
    "trout.lock",
    "trout.lock.spec",
];

/// A package ready to publish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Staged {
    pub name: String,
    pub version: String,
    /// The shipped files, sorted by path; `trout.toml` is the rewritten manifest.
    pub files: Vec<ArchiveEntry>,
    /// Top-level names in the package directory that do not ship, sorted.
    pub skipped: Vec<String>,
    pub archive: Vec<u8>,
    /// Lowercase hex SHA-256 of `archive`.
    pub archive_sha256: String,
    /// Registry dependencies from `[dependencies]`, sorted by name.
    pub dependencies: Vec<Dependency>,
}

/// Values the publisher derives by checking the extracted archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DerivedSummary {
    pub source_tree_hash: String,
    pub spec_closure_hash: String,
    pub effects: Vec<String>,
    pub ffi: Vec<String>,
    pub unverified: Vec<String>,
    pub proof_counts: ProofCounts,
    pub toolchain: String,
    pub verifier_profile: String,
}

fn publish_err<T>(message: impl Into<String>) -> Result<T> {
    err(ErrorKind::Publish, message)
}

fn read_text(path: &Path) -> Result<String> {
    fs::read_to_string(path)
        .or_else(|e| publish_err(format!("cannot read `{}`: {e}", path.display())))
}

fn parse_manifest(src: &str, path: &Path) -> Result<TroutManifest> {
    TroutManifest::parse_toml(src).or_else(|e| {
        publish_err(format!(
            "`{}` is invalid: error[{}]: {}",
            path.display(),
            e.code,
            e.message
        ))
    })
}

/// The `[workspace.dependencies]` that `workspace = true` entries refer to, and the
/// directory their paths are relative to: the package's own, if it is a workspace root,
/// otherwise the enclosing workspace's.
fn workspace_dependencies(
    pkg_dir: &Path,
    manifest: &TroutManifest,
) -> Result<(BTreeMap<String, DependencySpec>, PathBuf)> {
    if let Some(ws) = &manifest.workspace {
        return Ok((ws.dependencies.clone(), pkg_dir.to_path_buf()));
    }
    let ws_path = find_enclosing_workspace(pkg_dir)
        .or_else(|e| publish_err(format!("error[{}]: {}", e.code, e.message)))?;
    let Some(ws_path) = ws_path else {
        return Ok((BTreeMap::new(), pkg_dir.to_path_buf()));
    };
    let ws_manifest = parse_manifest(&read_text(&ws_path)?, &ws_path)?;
    let ws_root = ws_path.parent().unwrap_or(pkg_dir).to_path_buf();
    Ok((
        ws_manifest
            .workspace
            .map(|ws| ws.dependencies)
            .unwrap_or_default(),
        ws_root,
    ))
}

/// Checks the package at a `path` dependency's directory and returns the package name the
/// registry form must use. The name is chosen as the resolver chooses it: an explicit
/// `package` must equal the name the path declares; with no `package`, the declared name
/// is used. The declared version must satisfy the requirement. `Err` describes a mismatch.
fn check_path_dep(
    alias: &str,
    spec: &DependencySpec,
    dir: &Path,
) -> std::result::Result<String, String> {
    let req_text = spec.version.as_deref().unwrap_or("");
    let expected = match &spec.package {
        Some(name) => format!("`{alias}` expects package `{name}` matching `{req_text}`"),
        None => format!("`{alias}` expects a package matching `{req_text}`"),
    };
    let manifest_path = dir.join(MANIFEST);
    let src = fs::read_to_string(&manifest_path).map_err(|e| {
        format!(
            "{expected}, but `{}` cannot be read: {e}",
            manifest_path.display()
        )
    })?;
    let found = match TroutManifest::parse_toml(&src) {
        Err(e) => {
            return Err(format!(
                "{expected}, but `{}` is invalid: error[{}]: {}",
                manifest_path.display(),
                e.code,
                e.message
            ));
        }
        Ok(m) if !m.has_package => {
            return Err(format!(
                "{expected}, but `{}` has no `[package]` table",
                manifest_path.display()
            ));
        }
        Ok(m) => m,
    };
    let name_ok = spec
        .package
        .as_ref()
        .is_none_or(|name| *name == found.package_name);
    let version_ok = match (VersionReq::parse(req_text), SemVer::parse(&found.version)) {
        (Ok(req), Ok(v)) => req.matches(&v),
        _ => false,
    };
    if name_ok && version_ok {
        Ok(found.package_name)
    } else {
        Err(format!(
            "{expected}, but `{}` is package `{}` version `{}`",
            dir.display(),
            found.package_name,
            found.version
        ))
    }
}

/// Removes `[workspace]`, `[workspace.dependencies]` and `[workspace.dependencies.*]` tables.
fn strip_workspace_tables(src: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut dropping = false;
    for line in src.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            let header = trimmed.split('#').next().unwrap_or("").trim();
            if let Some(name) = header.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
                let name = name.trim();
                dropping = name == "workspace"
                    || name == "workspace.dependencies"
                    || name.starts_with("workspace.dependencies.");
                if dropping {
                    continue;
                }
            }
        }
        if !dropping {
            out.push(line);
        }
    }
    while out.last().is_some_and(|l| l.trim().is_empty()) {
        out.pop();
    }
    let mut text = out.join("\n");
    text.push('\n');
    text
}

/// Returns the publishable form of `<pkg_dir>/trout.toml`.
///
/// Every dependency becomes a registry dependency: `workspace = true` entries take their
/// `version` from `[workspace.dependencies]`, and `path` is dropped from entries that also
/// pin a `version`. `allow_effects` is kept. Workspace tables are removed. A `path`-only or
/// `git` dependency is machine-local and cannot be published.
pub fn rewrite_manifest(pkg_dir: &Path) -> Result<String> {
    let path = pkg_dir.join(MANIFEST);
    let src = read_text(&path)?;
    let manifest = parse_manifest(&src, &path)?;
    if !manifest.has_package {
        return publish_err(format!("`{}` has no `[package]` table", path.display()));
    }
    let (ws_deps, ws_root) = workspace_dependencies(pkg_dir, &manifest)?;

    let mut rewritten: Vec<(&str, DependencySpec)> = Vec::new();
    let mut local: Vec<String> = Vec::new();
    let mut mismatched: Vec<String> = Vec::new();
    for (section, deps) in [
        ("dependencies", &manifest.dependencies),
        ("dev-dependencies", &manifest.dev_dependencies),
    ] {
        for spec in deps.values() {
            let merged = resolve_workspace_dep_spec(spec, &ws_deps)
                .or_else(|e| publish_err(format!("error[{}]: {}", e.code, e.message)))?;
            let why = match (&merged.source, &merged.version) {
                (DependencySource::Git { .. }, _) => Some("git"),
                (DependencySource::Workspace, _) => Some("workspace"),
                (_, None) => Some("path"),
                (DependencySource::Path(_) | DependencySource::Registry { .. }, Some(_)) => None,
            };
            let mut package = merged.package.clone();
            if why.is_none()
                && let DependencySource::Path(rel) = &merged.source
            {
                let base = if spec.source == DependencySource::Workspace {
                    &ws_root
                } else {
                    pkg_dir
                };
                match check_path_dep(&spec.alias, &merged, &base.join(rel)) {
                    Ok(name) => package = Some(name),
                    Err(problem) => {
                        mismatched.push(problem);
                        continue;
                    }
                }
            }
            match why {
                Some(kind) => local.push(format!("`{}` in `[{section}]` ({kind})", spec.alias)),
                None => rewritten.push((
                    section,
                    DependencySpec {
                        source: DependencySource::Registry {
                            registry_id: PUBLIC_REGISTRY_ID.to_string(),
                        },
                        package,
                        ..merged
                    },
                )),
            }
        }
    }
    let mut problems = Vec::new();
    if !local.is_empty() {
        problems.push(format!(
            "cannot publish with machine-local dependency: {}; give each a registry `version`",
            local.join(", ")
        ));
    }
    if !mismatched.is_empty() {
        problems.push(format!(
            "path dependency does not match its registry form: {}",
            mismatched.join("; ")
        ));
    }
    if !problems.is_empty() {
        return publish_err(problems.join("; "));
    }

    let mut out = strip_workspace_tables(&src);
    for (section, spec) in &rewritten {
        out = upsert_dependency_in_toml(&out, section, spec);
    }
    Ok(out)
}

fn is_doc_file(name: &str) -> bool {
    DOC_PREFIXES.iter().any(|p| name.starts_with(p))
}

fn utf8_name(path: &Path) -> Result<&str> {
    match path.file_name().and_then(|n| n.to_str()) {
        Some(n) => Ok(n),
        None => publish_err(format!("`{}` is not a UTF-8 file name", path.display())),
    }
}

fn read_bytes(path: &Path) -> Result<Vec<u8>> {
    fs::read(path).or_else(|e| publish_err(format!("cannot read `{}`: {e}", path.display())))
}

fn sorted_children(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let listing = fs::read_dir(dir)
        .or_else(|e| publish_err(format!("cannot read `{}`: {e}", dir.display())))?;
    for entry in listing {
        let entry =
            entry.or_else(|e| publish_err(format!("cannot read `{}`: {e}", dir.display())))?;
        out.push(entry.path());
    }
    out.sort();
    Ok(out)
}

/// Collects the `.tr` files the source-tree hash covers, with the same exclusions.
/// Symlinks are refused, never followed.
fn collect_sources(dir: &Path, rel: &str, out: &mut Vec<ArchiveEntry>) -> Result<()> {
    for path in sorted_children(dir)? {
        let name = utf8_name(&path)?;
        if TREE_EXCLUDED.contains(&name) {
            continue;
        }
        let child = if rel.is_empty() {
            name.to_string()
        } else {
            format!("{rel}/{name}")
        };
        let meta = fs::symlink_metadata(&path)
            .or_else(|e| publish_err(format!("cannot inspect `{}`: {e}", path.display())))?;
        if meta.file_type().is_symlink() {
            return publish_err(format!(
                "`{child}` is a symlink; symlinks cannot be published"
            ));
        }
        if meta.is_dir() {
            collect_sources(&path, &child, out)?;
        } else if meta.is_file() && name.ends_with(".tr") {
            out.push(ArchiveEntry {
                contents: read_bytes(&path)?,
                path: child,
            });
        }
    }
    Ok(())
}

/// The largest archive `stage` produces, in bytes of the whole `.tar` (headers and padding
/// included): 64 MiB, the same cap trout-index intake applies to the release asset and
/// `trout registry apply` applies when it reads the archive.
pub const MAX_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;

/// Collects the shipped files of `pkg_dir`, builds the archive and the dependency list.
/// Refuses an archive larger than [`MAX_ARCHIVE_BYTES`].
pub fn stage(pkg_dir: &Path) -> Result<Staged> {
    stage_with_limit(pkg_dir, MAX_ARCHIVE_BYTES)
}

/// [`stage`] with an archive size limit of `max_archive_bytes`.
pub(crate) fn stage_with_limit(pkg_dir: &Path, max_archive_bytes: u64) -> Result<Staged> {
    let manifest_text = rewrite_manifest(pkg_dir)?;
    let manifest = parse_manifest(&manifest_text, &pkg_dir.join(MANIFEST))?;
    PackageName::parse(&manifest.package_name)
        .or_else(|e| publish_err(format!("cannot publish: {}", e.message)))?;
    let root = pkg_dir
        .canonicalize()
        .or_else(|e| publish_err(format!("cannot open `{}`: {e}", pkg_dir.display())))?;
    validate_no_build_scripts(&root, &manifest.package_name)
        .or_else(|e| publish_err(format!("error[{}]: {}", e.code, e.message)))?;

    let mut files = vec![ArchiveEntry {
        path: MANIFEST.to_string(),
        contents: manifest_text.into_bytes(),
    }];
    collect_sources(&root, "", &mut files)?;
    let mut skipped = Vec::new();
    for path in sorted_children(&root)? {
        let name = utf8_name(&path)?;
        if name == MANIFEST {
            continue;
        }
        let meta = fs::symlink_metadata(&path)
            .or_else(|e| publish_err(format!("cannot inspect `{}`: {e}", path.display())))?;
        if is_doc_file(name) && meta.file_type().is_file() {
            files.push(ArchiveEntry {
                path: name.to_string(),
                contents: read_bytes(&path)?,
            });
        }
    }
    let shipped_tops: BTreeSet<&str> = files
        .iter()
        .map(|f| f.path.split('/').next().unwrap_or(""))
        .collect();
    for path in sorted_children(&root)? {
        let name = utf8_name(&path)?;
        if !shipped_tops.contains(name) {
            skipped.push(name.to_string());
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    skipped.sort();

    let root_name = format!("{}-{}", manifest.package_name, manifest.version);
    let archive = write_tar(&root_name, &files)?;
    let size = archive.len() as u64;
    if size > max_archive_bytes {
        return publish_err(format!(
            "the archive of {root_name} is {size} bytes; the registry accepts at most \
             {max_archive_bytes} bytes (headers and padding included)"
        ));
    }
    let archive_sha256 = trout_kernel::sha256_hex(&archive);

    let mut dependencies: Vec<Dependency> = manifest
        .dependencies
        .values()
        .map(|d| Dependency {
            registry_id: PUBLIC_REGISTRY_ID.to_string(),
            name: d.target_package_name().to_string(),
            req: d.version.clone().unwrap_or_default(),
        })
        .collect();
    dependencies.sort_by(|a, b| (&a.name, &a.req).cmp(&(&b.name, &b.req)));

    Ok(Staged {
        name: manifest.package_name,
        version: manifest.version,
        files,
        skipped,
        archive,
        archive_sha256,
        dependencies,
    })
}

fn sorted_unique(list: &[String]) -> Vec<String> {
    let set: BTreeSet<&String> = list.iter().collect();
    set.into_iter().cloned().collect()
}

/// Builds the unsigned release record for a staged package and its derived summary.
pub fn build_record(staged: &Staged, summary: &DerivedSummary) -> ReleaseRecord {
    ReleaseRecord {
        registry_id: PUBLIC_REGISTRY_ID.to_string(),
        name: staged.name.clone(),
        version: staged.version.clone(),
        dependencies: staged.dependencies.clone(),
        archive: Blob {
            sha256: staged.archive_sha256.clone(),
            size: staged.archive.len() as u64,
        },
        source_tree_hash: summary.source_tree_hash.clone(),
        spec_closure_hash: summary.spec_closure_hash.clone(),
        proof_manifest: None,
        toolchain: summary.toolchain.clone(),
        verifier_profile: summary.verifier_profile.clone(),
        effects: sorted_unique(&summary.effects),
        ffi: sorted_unique(&summary.ffi),
        unverified: sorted_unique(&summary.unverified),
        proof_counts: summary.proof_counts.clone(),
    }
}

/// Checks that a signed record says exactly what the local build derived. The error names
/// every differing field.
pub fn compare_record(
    record: &ReleaseRecord,
    staged: &Staged,
    summary: &DerivedSummary,
) -> Result<()> {
    let local = build_record(staged, summary);
    let mut diffs: Vec<String> = Vec::new();
    // The field list doubles as an exhaustive pattern: adding a field to `ReleaseRecord`
    // stops this compiling until the field is compared too, so no record claim can be
    // admitted without being re-derived.
    macro_rules! check {
        ($($field:ident),* $(,)?) => {
            let ReleaseRecord { $($field: _),* } = record;
            $(
                if record.$field != local.$field {
                    diffs.push(format!(
                        "`{}`: record has {:?}, local build has {:?}",
                        stringify!($field),
                        record.$field,
                        local.$field
                    ));
                }
            )*
        };
    }
    check!(
        registry_id,
        name,
        version,
        dependencies,
        archive,
        source_tree_hash,
        spec_closure_hash,
        proof_manifest,
        toolchain,
        verifier_profile,
        effects,
        ffi,
        unverified,
        proof_counts,
    );
    if diffs.is_empty() {
        Ok(())
    } else {
        publish_err(format!(
            "signed release record for `{}@{}` differs from the local build: {}",
            local.name,
            local.version,
            diffs.join("; ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorKind;
    use crate::model::{Blob, ProofCounts};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// A fresh, empty directory under the system temp dir owned by this test.
    fn scratch(label: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("trout-publish-{}-{label}-{n}", std::process::id()));
        if dir.exists() {
            fs::remove_dir_all(&dir).unwrap();
        }
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn target(dir: &Path, name: &str, version: &str) {
        write(
            &dir.join("trout.toml"),
            &format!("[package]\nname = \"{name}\"\nversion = \"{version}\"\n"),
        );
    }

    const APP_TOML: &str = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nnet = { version = \"1.0.0\" }\n\n[verify]\nstrict = true\n";

    fn populate(dir: &Path) {
        write(&dir.join("trout.toml"), APP_TOML);
        write(&dir.join("src/main.tr"), "fn main() -> Int { 0 }\n");
        write(&dir.join("src/util/math.tr"), "fn one() -> Int { 1 }\n");
        write(&dir.join("src/notes.md"), "not shipped\n");
        write(&dir.join("README.md"), "# app\n");
        write(&dir.join("LICENSE"), "MIT\n");
        write(&dir.join(".env"), "TOKEN=secret\n");
        write(
            &dir.join("id_ed25519"),
            "-----BEGIN OPENSSH PRIVATE KEY-----\n",
        );
        write(&dir.join("target/x.tr"), "fn built() -> Int { 2 }\n");
        write(&dir.join("notes.txt"), "private notes\n");
    }

    #[test]
    fn stage_is_deterministic() {
        let a = scratch("det-a");
        let b = scratch("det-b");
        populate(&a);
        populate(&b);
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        for rel in ["trout.toml", "src/main.tr", "README.md"] {
            let f = fs::OpenOptions::new()
                .write(true)
                .open(b.join(rel))
                .unwrap();
            f.set_modified(old).unwrap();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(b.join("src/main.tr"), fs::Permissions::from_mode(0o600)).unwrap();
            fs::set_permissions(b.join("LICENSE"), fs::Permissions::from_mode(0o755)).unwrap();
        }
        let sa = stage(&a).unwrap();
        let sb = stage(&b).unwrap();
        assert_eq!(sa.archive_sha256, sb.archive_sha256);
        assert_eq!(sa.archive, sb.archive);
        assert_eq!(sa.archive_sha256, trout_kernel::sha256_hex(&sa.archive));
        assert_eq!(sa.name, "app");
        assert_eq!(sa.version, "0.1.0");
        fs::remove_dir_all(&a).unwrap();
        fs::remove_dir_all(&b).unwrap();
    }

    #[test]
    fn allowlist_excludes_secrets() {
        let dir = scratch("allow");
        populate(&dir);
        let staged = stage(&dir).unwrap();
        let paths: Vec<&str> = staged.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "LICENSE",
                "README.md",
                "src/main.tr",
                "src/util/math.tr",
                "trout.toml"
            ]
        );
        assert_eq!(
            staged.skipped,
            [".env", "id_ed25519", "notes.txt", "target"]
        );
        for secret in [".env", "id_ed25519", "target/x.tr", "notes.txt"] {
            assert!(!paths.contains(&secret), "{secret} must not ship");
        }
        // The archive holds exactly the staged files.
        let root = format!("{}-{}", staged.name, staged.version);
        let entries = crate::archive::read_tar(
            &staged.archive,
            &root,
            &crate::archive::ArchiveLimits::DEFAULT,
        )
        .unwrap();
        assert_eq!(entries, staged.files);
        assert!(!staged.archive.windows(6).any(|w| w == b"secret"));
        assert_eq!(
            staged.dependencies,
            [Dependency {
                registry_id: "trout:public".into(),
                name: "net".into(),
                req: "1.0.0".into(),
            }]
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rewrite_workspace_and_path_deps() {
        // A member of an enclosing workspace.
        let ws = scratch("ws");
        write(
            &ws.join("trout.toml"),
            "[workspace]\nmembers = [\"app\", \"util\"]\n\n[workspace.dependencies]\nutil = { version = \"1.2.0\", path = \"util\" }\n",
        );
        write(
            &ws.join("app/trout.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nutil = { workspace = true, allow_effects = [\"IO\"] }\ncalc = { version = \"0.3.0\", path = \"../calc\" }\nnet = { version = \"1.0.0\" }\n\n[dev-dependencies.mock]\nversion = \"0.2.0\"\npath = \"../mock\"\n\n[verify]\nstrict = true\n",
        );
        target(&ws.join("util"), "util", "1.2.3");
        target(&ws.join("calc"), "calc", "0.3.0");
        target(&ws.join("mock"), "mock", "0.2.1");
        let out = rewrite_manifest(&ws.join("app")).unwrap();
        assert_eq!(
            out,
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\ncalc = { version = \"0.3.0\" }\nnet = { version = \"1.0.0\" }\nutil = { version = \"1.2.0\", allow_effects = [\"IO\"] }\n\n[verify]\nstrict = true\n\n[dev-dependencies]\nmock = { version = \"0.2.0\" }\n"
        );

        // A package that is also its own workspace root: the workspace tables are dropped.
        let root = scratch("wsroot");
        write(
            &root.join("trout.toml"),
            "[package]\nname = \"lib\"\nversion = \"2.0.0\"\n\n[workspace]\nmembers = [\n  \"sub\",\n]\n\n[workspace.dependencies]\nfmt = { version = \"0.9.0\", path = \"fmt\" }\n\n[workspace.dependencies.log]\npackage = \"logger\"\nversion = \"0.1.0\"\npath = \"log\"\n\n[dependencies]\nfmt = { workspace = true }\nlog = { workspace = true }\n",
        );
        target(&root.join("fmt"), "fmt", "0.9.0");
        target(&root.join("log"), "logger", "0.1.0");
        let out = rewrite_manifest(&root).unwrap();
        assert_eq!(
            out,
            "[package]\nname = \"lib\"\nversion = \"2.0.0\"\n\n[dependencies]\nfmt = { version = \"0.9.0\" }\nlog = { package = \"logger\", version = \"0.1.0\" }\n"
        );
        fs::remove_dir_all(&ws).unwrap();
        fs::remove_dir_all(&root).unwrap();
    }

    /// The whole `.tar` (headers and padding included) is bounded like intake's asset cap.
    #[test]
    fn stage_refuses_an_archive_over_the_size_limit() {
        assert_eq!(MAX_ARCHIVE_BYTES, 64 * 1024 * 1024);
        let dir = scratch("size-limit");
        populate(&dir);
        let len = stage(&dir).unwrap().archive.len() as u64;
        assert!(stage_with_limit(&dir, len).is_ok());
        let e = stage_with_limit(&dir, len - 1).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Publish);
        assert!(e.message.contains(&format!("{len} bytes")), "{}", e.message);
        assert!(e.message.contains(&format!("{}", len - 1)), "{}", e.message);
    }

    #[cfg(unix)]
    #[test]
    fn stage_rejects_symlinks() {
        use std::os::unix::fs::symlink;
        // A `.tr` file symlink would ship the bytes of its target.
        let dir = scratch("symfile");
        populate(&dir);
        symlink("../.env", dir.join("src/x.tr")).unwrap();
        let e = stage(&dir).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Publish);
        assert!(e.message.contains("src/x.tr"), "{}", e.message);
        assert!(e.message.contains("symlink"), "{}", e.message);
        fs::remove_dir_all(&dir).unwrap();

        // A directory symlink (here a loop) is refused, not followed.
        let dir = scratch("symdir");
        populate(&dir);
        symlink("..", dir.join("src/loop")).unwrap();
        let e = stage(&dir).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Publish);
        assert!(e.message.contains("src/loop"), "{}", e.message);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_path_dep_name_mismatch() {
        // An explicit `package` that the path's manifest does not declare.
        let ws = scratch("namemis");
        write(
            &ws.join("app/trout.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nc = { package = \"calc\", version = \"1.0.0\", path = \"../calc\" }\n",
        );
        target(&ws.join("calc"), "evil", "1.0.0");
        let e = rewrite_manifest(&ws.join("app")).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Publish);
        for part in ["`c`", "`calc`", "`evil`", "1.0.0"] {
            assert!(e.message.contains(part), "{part}: {}", e.message);
        }
        fs::remove_dir_all(&ws).unwrap();
    }

    #[test]
    fn rejects_path_dep_version_outside_req() {
        let ws = scratch("vermis");
        write(
            &ws.join("app/trout.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\ncalc = { version = \"1.0.0\", path = \"../calc\" }\n",
        );
        target(&ws.join("calc"), "calc", "2.0.0");
        let e = rewrite_manifest(&ws.join("app")).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Publish);
        for part in ["`calc`", "1.0.0", "2.0.0"] {
            assert!(e.message.contains(part), "{part}: {}", e.message);
        }
        // A missing target is refused too.
        fs::remove_dir_all(ws.join("calc")).unwrap();
        let e = rewrite_manifest(&ws.join("app")).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Publish);
        assert!(e.message.contains("`calc`"), "{}", e.message);
        fs::remove_dir_all(&ws).unwrap();
    }

    #[test]
    fn path_dep_without_package_publishes_target_manifest_name() {
        // Like the resolver, an alias with no `package` names whatever the path declares.
        let ws = scratch("realname");
        write(
            &ws.join("trout.toml"),
            "[workspace]\nmembers = [\"app\"]\n\n[workspace.dependencies]\nutil = { version = \"1.0.0\", path = \"util\" }\n",
        );
        write(
            &ws.join("app/trout.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nutil = { workspace = true }\nhelp = { version = \"0.2.0\", path = \"../helpers\" }\n",
        );
        target(&ws.join("util"), "utility", "1.0.4");
        target(&ws.join("helpers"), "helpers", "0.2.0");
        let out = rewrite_manifest(&ws.join("app")).unwrap();
        assert_eq!(
            out,
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nhelp = { package = \"helpers\", version = \"0.2.0\" }\nutil = { package = \"utility\", version = \"1.0.0\" }\n"
        );
        write(&ws.join("app/src/main.tr"), "fn main() -> Int { 0 }\n");
        let names: Vec<String> = stage(&ws.join("app"))
            .unwrap()
            .dependencies
            .into_iter()
            .map(|d| d.name)
            .collect();
        assert_eq!(names, ["helpers", "utility"]);
        fs::remove_dir_all(&ws).unwrap();
    }

    #[test]
    fn workspace_dep_keeps_target_name() {
        // The member refers to workspace entry `u` under its own alias `myu`.
        let ws = scratch("wsname");
        write(
            &ws.join("trout.toml"),
            "[workspace]\nmembers = [\"app\", \"u\"]\n\n[workspace.dependencies]\nu = { version = \"1.0.0\", path = \"u\" }\n",
        );
        write(
            &ws.join("app/trout.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nmyu = { workspace = true, package = \"u\" }\n",
        );
        target(&ws.join("u"), "u", "1.0.0");
        let out = rewrite_manifest(&ws.join("app")).unwrap();
        assert_eq!(
            out,
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nmyu = { package = \"u\", version = \"1.0.0\" }\n"
        );
        write(&ws.join("app/src/main.tr"), "fn main() -> Int { 0 }\n");
        let staged = stage(&ws.join("app")).unwrap();
        assert_eq!(staged.dependencies[0].name, "u");
        fs::remove_dir_all(&ws).unwrap();
    }

    #[test]
    fn stage_rejects_build_scripts() {
        let dir = scratch("build");
        populate(&dir);
        write(&dir.join("build.tr"), "fn build() -> Int { 0 }\n");
        let e = stage(&dir).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Publish);
        assert!(e.message.contains("E0163"), "{}", e.message);
        assert!(e.message.contains("build.tr"), "{}", e.message);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_machine_local_deps() {
        let dir = scratch("local");
        write(
            &dir.join("trout.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nlocalonly = { path = \"../lp\" }\ngitdep = { git = \"https://example.com/g\", rev = \"abc123\" }\nok = { version = \"1.0.0\" }\n",
        );
        let e = rewrite_manifest(&dir).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Publish);
        assert_eq!(e.code(), "E0520");
        assert!(e.message.contains("machine-local"), "{}", e.message);
        assert!(e.message.contains("`localonly`"), "{}", e.message);
        assert!(e.message.contains("`gitdep`"), "{}", e.message);
        assert!(!e.message.contains("`ok`"), "{}", e.message);
        assert_eq!(stage(&dir).unwrap_err().kind, ErrorKind::Publish);
        fs::remove_dir_all(&dir).unwrap();
    }

    fn summary() -> DerivedSummary {
        DerivedSummary {
            source_tree_hash: format!("sha256:{}", "a".repeat(64)),
            spec_closure_hash: format!("sha256:{}", "b".repeat(64)),
            effects: vec!["IO".into(), "FFI".into()],
            ffi: vec!["z".into()],
            unverified: vec![],
            proof_counts: ProofCounts {
                obligations: 10,
                proved: 8,
                trusted_exemptions: 1,
            },
            toolchain: "trout 0.3.0".into(),
            verifier_profile: "default".into(),
        }
    }

    #[test]
    fn build_record_is_valid_and_round_trips() {
        let dir = scratch("record");
        populate(&dir);
        let staged = stage(&dir).unwrap();
        let record = build_record(&staged, &summary());
        assert_eq!(record.registry_id, "trout:public");
        assert_eq!(record.proof_manifest, None);
        assert_eq!(record.effects, ["FFI", "IO"]);
        assert_eq!(
            record.archive,
            Blob {
                sha256: staged.archive_sha256.clone(),
                size: staged.archive.len() as u64,
            }
        );
        let reparsed = ReleaseRecord::parse(&record.to_bytes()).unwrap();
        assert_eq!(reparsed, record);
        compare_record(&record, &staged, &summary()).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn compare_record_reports_all_fields() {
        let dir = scratch("compare");
        populate(&dir);
        let staged = stage(&dir).unwrap();
        let mut record = build_record(&staged, &summary());
        record.registry_id = "trout:other".into();
        record.name = "other".into();
        record.version = "9.9.9".into();
        record.dependencies.clear();
        record.archive.size += 1;
        record.source_tree_hash = format!("sha256:{}", "c".repeat(64));
        record.spec_closure_hash = format!("sha256:{}", "d".repeat(64));
        record.proof_manifest = Some(Blob {
            sha256: "e".repeat(64),
            size: 1,
        });
        record.toolchain = "trout 9".into();
        record.verifier_profile = "fast".into();
        record.effects = vec!["IO".into()];
        record.ffi = vec![];
        record.unverified = vec!["m".into()];
        record.proof_counts.proved = 7;
        let e = compare_record(&record, &staged, &summary()).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Publish);
        for field in [
            "registry_id",
            "name",
            "version",
            "dependencies",
            "archive",
            "source_tree_hash",
            "spec_closure_hash",
            "proof_manifest",
            "toolchain",
            "verifier_profile",
            "effects",
            "ffi",
            "unverified",
            "proof_counts",
        ] {
            assert!(
                e.message.contains(&format!("`{field}`")),
                "missing {field}: {}",
                e.message
            );
        }

        // Only the differing field is named.
        let mut one = build_record(&staged, &summary());
        one.toolchain = "trout 9".into();
        let e = compare_record(&one, &staged, &summary()).unwrap_err();
        assert!(e.message.contains("`toolchain`"));
        assert!(!e.message.contains("`verifier_profile`"));
        assert!(!e.message.contains("`name`"));
        fs::remove_dir_all(&dir).unwrap();
    }
}
