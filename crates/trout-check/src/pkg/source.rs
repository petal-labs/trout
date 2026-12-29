//! Package source management: deterministic SHA-256 source-tree Merkle hashing,
//! build-script rejection, safe commit/tag-pinned git fetching, global `~/.trout/cache`,
//! and offline `vendor/` materialization.

use crate::manifest::ManifestError;
use crate::pkg::semver::SemVer;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use trout_core::{Sha256, sha256_hex};

/// Forbidden compile-time build script files at any Trout package root.
pub const FORBIDDEN_BUILD_SCRIPTS: &[&str] = &[
    "build.tr",
    "build.rs",
    "postinstall.tr",
    "postinstall.sh",
    "preinstall.sh",
];

/// Rejects any package directory containing arbitrary build/install scripts (`E0163`).
pub fn validate_no_build_scripts(pkg_dir: &Path, pkg_label: &str) -> Result<(), ManifestError> {
    for script in FORBIDDEN_BUILD_SCRIPTS {
        if pkg_dir.join(script).exists() {
            return Err(ManifestError {
                code: "E0163",
                message: format!(
                    "package `{pkg_label}` contains forbidden build script `{script}`; arbitrary compile-time build scripts are prohibited in Trout (use declarative `[ffi]` gated behind root `[trust]`)"
                ),
            });
        }
    }
    Ok(())
}

/// Resolves Trout's global content-addressed cache directory (`$TROUT_CACHE_DIR` or `~/.trout/cache`).
/// Falls back cleanly to `<fallback_root>/.trout-cache` if `$HOME/.trout/cache` is not writable.
pub fn global_cache_dir(fallback_root: Option<&Path>) -> PathBuf {
    if let Some(override_dir) = std::env::var_os("TROUT_CACHE_DIR")
        && !override_dir.is_empty()
    {
        return PathBuf::from(override_dir);
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        let candidate = PathBuf::from(home).join(".trout").join("cache");
        if fs::create_dir_all(&candidate).is_ok() {
            return candidate;
        }
    }
    if let Some(root) = fallback_root {
        return root.join(".trout-cache");
    }
    std::env::temp_dir().join("trout-cache")
}

/// Computes a deterministic SHA-256 Merkle hash over a package's source tree
/// (`trout.toml` and all `.tr` source/spec files, excluding `.git`, `target`,
/// `.trout-cache`, `vendor`, `proofs`, and lockfiles).
///
/// Rejects symlinks escaping the package root (`E0164`).
pub fn compute_tree_merkle_hash(pkg_dir: &Path) -> Result<String, ManifestError> {
    compute_tree_merkle_hash_with_manifest(pkg_dir, None)
}

/// [`compute_tree_merkle_hash`] as if the package's own `trout.toml` held `manifest`
/// (when given): the hash a pending manifest edit will have once it is written.
pub fn compute_tree_merkle_hash_with_manifest(
    pkg_dir: &Path,
    manifest: Option<&[u8]>,
) -> Result<String, ManifestError> {
    hash_tree(&source_files(pkg_dir)?, manifest, false)
}

/// Only editable checkouts canonicalize line endings. Authenticated registry
/// trees and Git pins keep the v1 byte-exact leaf algorithm.
pub(super) fn hash_tree(
    files: &BTreeMap<String, PathBuf>,
    manifest: Option<&[u8]>,
    checkout: bool,
) -> Result<String, ManifestError> {
    let hash = |path: &str, bytes: &[u8]| {
        // Neither Trout nor the manifest grammar permits a physical newline
        // inside a string. Escapes, standalone CR and binary bytes stay intact.
        let manifest = path.rsplit('/').next() == Some("trout.toml");
        if checkout
            && (manifest || bytes.contains(&b'\r'))
            && !bytes.contains(&0)
            && let Ok(text) = std::str::from_utf8(bytes)
        {
            let text = text.replace("\r\n", "\n");
            let text = if manifest {
                crate::manifest::checkout_manifest(&text)
            } else {
                text
            };
            return file_leaf_hash(path, text.as_bytes());
        }
        file_leaf_hash(path, bytes)
    };
    let mut leaves = BTreeMap::new();
    for (rel, path) in files {
        let bytes = fs::read(path).map_err(|e| ManifestError {
            code: "E0150",
            message: format!("failed reading {}: {e}", path.display()),
        })?;
        leaves.insert(rel.as_str(), hash(rel, &bytes));
    }
    if let Some(bytes) = manifest {
        leaves.insert("trout.toml", hash("trout.toml", bytes));
    }
    let mut merkle = Sha256::new();
    merkle.update(b"trout-tree-merkle-v1\0");
    for (rel_path, leaf_hash) in &leaves {
        merkle.update(rel_path.as_bytes());
        merkle.update(b"=");
        merkle.update(leaf_hash.as_bytes());
        merkle.update(b"\0");
    }
    Ok(format!("sha256:{}", merkle.finalize_hex()))
}

/// Hashing, spec closures and vendor copies must see the same contained files.
pub(super) fn source_files(dir: &Path) -> Result<BTreeMap<String, PathBuf>, ManifestError> {
    let root = dir.canonicalize().map_err(|e| ManifestError {
        code: "E0150",
        message: format!("failed canonicalizing {}: {e}", dir.display()),
    })?;
    let mut files = BTreeMap::new();
    collect_source_files(&root, &root, &mut files)?;
    Ok(files)
}

fn collect_source_files(
    root: &Path,
    dir: &Path,
    files: &mut BTreeMap<String, PathBuf>,
) -> Result<(), ManifestError> {
    let entries = fs::read_dir(dir).map_err(|e| ManifestError {
        code: "E0150",
        message: format!("failed reading directory `{}`: {e}", dir.display()),
    })?;
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| ManifestError {
            code: "E0150",
            message: format!("failed reading entry in `{}`: {e}", dir.display()),
        })?;
        paths.push(entry.path());
    }
    paths.sort();

    let mut seen = std::collections::BTreeSet::new();
    for path in paths {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| crate::paths::invalid(&path))?;
        if matches!(
            name,
            ".git"
                | "target"
                | ".trout-cache"
                | "vendor"
                | "proofs"
                | "trout.lock"
                | "trout.lock.spec"
        ) {
            continue;
        }
        let meta = fs::symlink_metadata(&path).map_err(|e| ManifestError {
            code: "E0150",
            message: format!("failed inspecting `{}`: {e}", path.display()),
        })?;
        if crate::paths::is_link(&meta) {
            let resolved = path.canonicalize().map_err(|e| ManifestError {
                code: "E0164",
                message: format!("broken symlink `{}`: {e}", path.display()),
            })?;
            if !resolved.starts_with(root) || !resolved.is_file() {
                return Err(ManifestError {
                    code: "E0164",
                    message: format!(
                        "symlink `{}` is not a file inside package root `{}`",
                        path.display(),
                        root.display()
                    ),
                });
            }
        }
        let directory = meta.is_dir();
        if !directory && name != "trout.toml" && !name.ends_with(".tr") {
            continue;
        }
        if !seen.insert(name.to_lowercase()) || !crate::paths::component(name) {
            return Err(crate::paths::invalid(&path));
        }
        if directory {
            collect_source_files(root, &path, files)?;
        } else if path.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|_| crate::paths::invalid(&path))?;
            let rel = rel
                .to_str()
                .ok_or_else(|| crate::paths::invalid(rel))?
                .replace(std::path::MAIN_SEPARATOR, "/");
            files.insert(rel, path);
        } else {
            return Err(crate::paths::invalid(&path));
        }
    }
    Ok(())
}

/// The Merkle leaf of the file at package-relative path `rel` holding `bytes`.
fn file_leaf_hash(rel: &str, bytes: &[u8]) -> String {
    let mut fh = Sha256::new();
    fh.update(b"trout-file-v1\0");
    fh.update(rel.as_bytes());
    fh.update(b"\0");
    fh.update(&(bytes.len() as u64).to_le_bytes());
    fh.update(bytes);
    format!("sha256:{}", fh.finalize_hex())
}

/// Copies a package's reproducible source files (`trout.toml` and `*.tr`, skipping the
/// same directories [`compute_tree_merkle_hash`] skips) into `dest_dir` cleanly (removing
/// stale files first).
pub fn copy_package_tree(src_dir: &Path, dest_dir: &Path) -> Result<(), ManifestError> {
    let files = source_files(src_dir)?;
    if dest_dir.exists() {
        fs::remove_dir_all(dest_dir).map_err(|e| ManifestError {
            code: "E0150",
            message: format!("failed cleaning vendor dir `{}`: {e}", dest_dir.display()),
        })?;
    }
    fs::create_dir_all(dest_dir).map_err(|e| ManifestError {
        code: "E0150",
        message: format!("failed creating vendor dir `{}`: {e}", dest_dir.display()),
    })?;
    for (rel, path) in files {
        let target = dest_dir.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| ManifestError {
                code: "E0150",
                message: format!("failed creating `{}`: {e}", parent.display()),
            })?;
        }
        fs::copy(&path, &target).map_err(|e| ManifestError {
            code: "E0150",
            message: format!(
                "failed copying `{}` to `{}`: {e}",
                path.display(),
                target.display()
            ),
        })?;
    }
    Ok(())
}

/// Safe, zero-hook git fetcher backed by a content-addressed cache directory.
pub struct GitCache {
    cache_dir: PathBuf,
    offline: bool,
}

impl GitCache {
    pub fn new(cache_dir: PathBuf, offline: bool) -> Self {
        Self { cache_dir, offline }
    }

    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    fn url_hash(url: &str) -> String {
        sha256_hex(url.as_bytes())
    }

    fn bare_repo_path(&self, url: &str) -> PathBuf {
        self.cache_dir
            .join("git")
            .join("repos")
            .join(Self::url_hash(url))
    }

    fn checkout_path(&self, url: &str, commit: &str) -> PathBuf {
        self.cache_dir
            .join("git")
            .join("checkouts")
            .join(format!("{}-{commit}", Self::url_hash(url)))
    }

    /// Ensures the bare mirror for `url` exists in the local cache (fetching updates unless offline).
    pub fn ensure_repo(&self, url: &str, force_fetch: bool) -> Result<PathBuf, ManifestError> {
        let bare = self.bare_repo_path(url);
        if bare.is_dir() {
            if !self.offline && force_fetch {
                run_git(
                    &[
                        "-c",
                        "core.hooksPath=/dev/null",
                        "-c",
                        "core.symlinks=false",
                        "-c",
                        "core.autocrlf=false",
                        "--git-dir",
                        git_path(&bare)?,
                        "fetch",
                        "--tags",
                        "--force",
                        "origin",
                        "+refs/heads/*:refs/heads/*",
                        "+refs/tags/*:refs/tags/*",
                    ],
                    None,
                )?;
            }
            return Ok(bare);
        }
        if self.offline {
            return Err(ManifestError {
                code: "E0161",
                message: format!(
                    "offline mode: git repository `{url}` is not cached in `{}` and no vendored copy was found",
                    self.cache_dir.display()
                ),
            });
        }
        let stage = GitStage::new(&bare)?;
        run_git(
            &[
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.symlinks=false",
                "clone",
                "--bare",
                "--",
                url,
                git_path(&stage.0)?,
            ],
            None,
        )?;
        stage.publish(&bare, "HEAD")?;
        Ok(bare)
    }

    /// Resolves a commit SHA or tag name to its full 40-character commit hash.
    pub fn resolve_commit(
        &self,
        url: &str,
        reference: &str,
        force_fetch: bool,
    ) -> Result<String, ManifestError> {
        let bare = self.ensure_repo(url, force_fetch)?;
        let rev_expr = format!("{reference}^{{commit}}");
        match run_git(
            &[
                "-c",
                "core.hooksPath=/dev/null",
                "--git-dir",
                git_path(&bare)?,
                "rev-parse",
                "--verify",
                &rev_expr,
            ],
            None,
        ) {
            Ok(out) => Ok(out.trim().to_string()),
            Err(_) if !self.offline && !force_fetch => {
                // Retry once after fetching latest tags/commits from remote
                self.ensure_repo(url, true)?;
                let out = run_git(
                    &[
                        "-c",
                        "core.hooksPath=/dev/null",
                        "--git-dir",
                        git_path(&bare)?,
                        "rev-parse",
                        "--verify",
                        &rev_expr,
                    ],
                    None,
                )?;
                Ok(out.trim().to_string())
            }
            Err(e) => Err(e),
        }
    }

    /// Lists all SemVer tags in the repository as `(SemVer, tag_name, full_commit_sha)` sorted ascending.
    pub fn list_semver_tags(
        &self,
        url: &str,
        force_fetch: bool,
    ) -> Result<Vec<(SemVer, String, String)>, ManifestError> {
        let bare = self.ensure_repo(url, force_fetch)?;
        let out = run_git(
            &[
                "-c",
                "core.hooksPath=/dev/null",
                "--git-dir",
                git_path(&bare)?,
                "tag",
                "-l",
            ],
            None,
        )?;
        let mut tags = Vec::new();
        for line in out.lines() {
            let tag = line.trim();
            if tag.is_empty() {
                continue;
            }
            if let Ok(ver) = SemVer::parse(tag) {
                let commit = self.resolve_commit(url, tag, false)?;
                tags.push((ver, tag.to_string(), commit));
            }
        }
        tags.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        Ok(tags)
    }

    /// Materializes an immutable, hook-free, symlink-free checkout of exact `commit` in the cache.
    pub fn checkout_commit(&self, url: &str, commit: &str) -> Result<PathBuf, ManifestError> {
        let dest = self.checkout_path(url, commit);
        let marker = dest.join(".trout-checkout-complete");
        if marker.is_file() {
            return Ok(dest);
        }
        let bare = self.ensure_repo(url, false)?;
        let stage = GitStage::new(&dest)?;
        let index_file = stage.0.with_extension("idx");
        let res = run_git(
            &[
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.symlinks=false",
                "-c",
                "core.autocrlf=false",
                "--git-dir",
                git_path(&bare)?,
                "--work-tree",
                git_path(&stage.0)?,
                "checkout",
                "--force",
                commit,
                "--",
                ".",
            ],
            Some(("GIT_INDEX_FILE", git_path(&index_file)?)),
        );
        let _ = fs::remove_file(&index_file);
        res?;
        fs::write(stage.0.join(".trout-checkout-complete"), commit.as_bytes()).map_err(|e| {
            ManifestError {
                code: "E0161",
                message: format!("failed writing checkout marker: {e}"),
            }
        })?;
        stage.publish(&dest, ".trout-checkout-complete")?;
        Ok(dest)
    }
}

fn git_path(path: &Path) -> Result<&str, ManifestError> {
    path.to_str().ok_or_else(|| crate::paths::invalid(path))
}

/// A private directory on the destination volume per clone or checkout.
struct GitStage(PathBuf);

impl GitStage {
    fn new(dest: &Path) -> Result<Self, ManifestError> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let failed = |e| ManifestError {
            code: "E0161",
            message: format!("creating Git cache stage: {e}"),
        };
        let parent = dest.parent().ok_or_else(|| crate::paths::invalid(dest))?;
        fs::create_dir_all(parent).map_err(failed)?;
        loop {
            let path = parent.join(format!(
                ".stage-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                result => {
                    result.map_err(failed)?;
                    return Ok(Self(path));
                }
            }
        }
    }

    fn publish(self, dest: &Path, marker: &str) -> Result<(), ManifestError> {
        match fs::rename(&self.0, dest) {
            Ok(()) => Ok(()),
            Err(_) if dest.join(marker).is_file() => Ok(()),
            Err(e) => Err(ManifestError {
                code: "E0161",
                message: format!("failed publishing Git cache {}: {e}", dest.display()),
            }),
        }
    }
}

impl Drop for GitStage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_git(args: &[&str], extra_env: Option<(&str, &str)>) -> Result<String, ManifestError> {
    let mut cmd = Command::new("git");
    cmd.args(args);
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    if let Some((k, v)) = extra_env {
        cmd.env(k, v);
    }
    let out = cmd.output().map_err(|e| ManifestError {
        code: "E0161",
        message: format!("failed spawning `git`: {e}"),
    })?;
    if !out.status.success() {
        return Err(ManifestError {
            code: "E0161",
            message: format!(
                "git command failed (`git {}`): {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        });
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `proofs/` folder is not package source: it changes no hash and is not copied.
    #[test]
    fn proofs_folder_does_not_change_package_hash() {
        let dir = std::env::temp_dir().join(format!("trout_proofs_hash_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("trout.toml"),
            "[package]\nname = \"m\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(dir.join("src/lib.tr"), "pub fn f() -> i64 { 1 }\n").unwrap();
        let before = compute_tree_merkle_hash(&dir).unwrap();

        fs::create_dir_all(dir.join("proofs")).unwrap();
        fs::write(dir.join("proofs/x.alethe"), "legacy bundle\n").unwrap();
        fs::write(dir.join("src/stray.alethe"), "legacy bundle\n").unwrap();
        assert_eq!(compute_tree_merkle_hash(&dir).unwrap(), before);

        let copy = std::env::temp_dir().join(format!("trout_proofs_copy_{}", std::process::id()));
        let _ = fs::remove_dir_all(&copy);
        copy_package_tree(&dir, &copy).unwrap();
        assert!(!copy.join("proofs").exists(), "proofs/ was copied");
        assert!(
            !copy.join("src/stray.alethe").exists(),
            ".alethe was copied"
        );
        assert!(copy.join("src/lib.tr").is_file());
        assert_eq!(compute_tree_merkle_hash(&copy).unwrap(), before);
        let _ = fs::remove_dir_all(&copy);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn merkle_hash_is_deterministic_and_detects_tampering_and_build_scripts() {
        let dir = std::env::temp_dir().join(format!("trout_merkle_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("trout.toml"),
            "[package]\nname = \"m\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(dir.join("src/lib.tr"), "pub fn f() -> i64 { 1 }\n").unwrap();

        validate_no_build_scripts(&dir, "m").unwrap();
        let h1 = compute_tree_merkle_hash(&dir).unwrap();
        let h2 = compute_tree_merkle_hash(&dir).unwrap();
        assert_eq!(h1, h2);

        // Copy tree to vendor dir -> identical Merkle hash
        let vendor = std::env::temp_dir().join(format!("trout_merkle_copy_{}", std::process::id()));
        let _ = fs::remove_dir_all(&vendor);
        copy_package_tree(&dir, &vendor).unwrap();
        assert_eq!(compute_tree_merkle_hash(&vendor).unwrap(), h1);
        let _ = fs::remove_dir_all(&vendor);

        // Tamper with source file -> Merkle hash MUST change
        fs::write(dir.join("src/lib.tr"), "pub fn f() -> i64 { 2 }\n").unwrap();
        assert_ne!(compute_tree_merkle_hash(&dir).unwrap(), h1);

        // Build script presence -> E0163
        fs::write(dir.join("build.rs"), "fn main() {}\n").unwrap();
        assert_eq!(
            validate_no_build_scripts(&dir, "m").unwrap_err().code,
            "E0163"
        );

        // Offline uncached git repo -> E0161; invalid URL/ref -> E0161
        let offline_git = GitCache::new(dir.join("empty_git_cache"), true);
        assert_eq!(
            offline_git
                .ensure_repo("file:///nonexistent/repo", false)
                .unwrap_err()
                .code,
            "E0161"
        );
        let online_git = GitCache::new(dir.join("empty_git_cache"), false);
        assert_eq!(
            online_git
                .ensure_repo("file:///nonexistent/repo", false)
                .unwrap_err()
                .code,
            "E0161"
        );
        assert!(!global_cache_dir(Some(&dir)).as_os_str().is_empty());

        // Symlink escaping package root -> E0164 (Unix)
        #[cfg(unix)]
        {
            let outside =
                std::env::temp_dir().join(format!("trout_symlink_out_{}", std::process::id()));
            fs::write(&outside, "secret").unwrap();
            let link = dir.join("escape.tr");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert_eq!(compute_tree_merkle_hash(&dir).unwrap_err().code, "E0164");
            let _ = fs::remove_file(&link);
            let _ = fs::remove_file(&outside);
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
