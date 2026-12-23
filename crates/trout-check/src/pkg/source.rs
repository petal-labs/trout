//! Package source management: deterministic SHA-256 source-tree Merkle hashing,
//! build-script rejection, safe commit/tag-pinned git fetching, global `~/.trout/cache`,
//! and offline `vendor/` materialization.

use crate::manifest::ManifestError;
use crate::pkg::semver::SemVer;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use trout_kernel::{Sha256, sha256_hex};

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
    let root = pkg_dir.canonicalize().map_err(|e| ManifestError {
        code: "E0150",
        message: format!(
            "failed canonicalizing package dir `{}`: {e}",
            pkg_dir.display()
        ),
    })?;
    let mut leaves: BTreeMap<String, String> = BTreeMap::new();
    collect_source_files(&root, &root, &mut leaves)?;
    if let Some(bytes) = manifest {
        leaves.insert(
            "trout.toml".to_string(),
            file_leaf_hash("trout.toml", bytes),
        );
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

/// Computes a deterministic SHA-256 Merkle hash over optional bundled Alethe certificates
/// in `<pkg_dir>/proofs/*.alethe`, returning `None` if no bundled proofs exist.
pub fn compute_proof_bundle_hash(pkg_dir: &Path) -> Result<Option<String>, ManifestError> {
    let root = pkg_dir.canonicalize().map_err(|e| ManifestError {
        code: "E0150",
        message: format!("failed canonicalizing `{}`: {e}", pkg_dir.display()),
    })?;
    let proofs_dir = root.join("proofs");
    if !proofs_dir.is_dir() {
        return Ok(None);
    }
    let mut leaves: BTreeMap<String, String> = BTreeMap::new();
    collect_proof_files(&root, &proofs_dir, &mut leaves)?;
    if leaves.is_empty() {
        return Ok(None);
    }
    let mut merkle = Sha256::new();
    merkle.update(b"trout-proof-bundle-merkle-v1\0");
    for (rel_path, leaf_hash) in &leaves {
        merkle.update(rel_path.as_bytes());
        merkle.update(b"=");
        merkle.update(leaf_hash.as_bytes());
        merkle.update(b"\0");
    }
    Ok(Some(format!("sha256:{}", merkle.finalize_hex())))
}

fn collect_source_files(
    root: &Path,
    dir: &Path,
    leaves: &mut BTreeMap<String, String>,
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

    for path in paths {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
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
        if meta.file_type().is_symlink() {
            let resolved = path.canonicalize().map_err(|e| ManifestError {
                code: "E0164",
                message: format!("broken symlink `{}`: {e}", path.display()),
            })?;
            if !resolved.starts_with(root) {
                return Err(ManifestError {
                    code: "E0164",
                    message: format!(
                        "symlink `{}` escapes package root `{}`",
                        path.display(),
                        root.display()
                    ),
                });
            }
        }
        if path.is_dir() {
            collect_source_files(root, &path, leaves)?;
        } else if name == "trout.toml" || name.ends_with(".tr") {
            let rel = relative_posix(root, &path)?;
            let bytes = fs::read(&path).map_err(|e| ManifestError {
                code: "E0150",
                message: format!("failed reading `{}`: {e}", path.display()),
            })?;
            let leaf = file_leaf_hash(&rel, &bytes);
            leaves.insert(rel, leaf);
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

fn collect_proof_files(
    root: &Path,
    dir: &Path,
    leaves: &mut BTreeMap<String, String>,
) -> Result<(), ManifestError> {
    let entries = fs::read_dir(dir).map_err(|e| ManifestError {
        code: "E0150",
        message: format!("failed reading proofs dir `{}`: {e}", dir.display()),
    })?;
    let mut paths = Vec::new();
    for entry in entries {
        paths.push(
            entry
                .map_err(|e| ManifestError {
                    code: "E0150",
                    message: format!("failed reading proofs entry: {e}"),
                })?
                .path(),
        );
    }
    paths.sort();
    for path in paths {
        if path.is_dir() {
            collect_proof_files(root, &path, leaves)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some("alethe") {
            let rel = relative_posix(root, &path)?;
            let bytes = fs::read(&path).map_err(|e| ManifestError {
                code: "E0150",
                message: format!("failed reading proof `{}`: {e}", path.display()),
            })?;
            let mut fh = Sha256::new();
            fh.update(b"trout-proof-file-v1\0");
            fh.update(rel.as_bytes());
            fh.update(b"\0");
            fh.update(&(bytes.len() as u64).to_le_bytes());
            fh.update(&bytes);
            leaves.insert(rel, format!("sha256:{}", fh.finalize_hex()));
        }
    }
    Ok(())
}

/// Copies a package's reproducible source files (`trout.toml`, `*.tr`, and `proofs/*.alethe`)
/// into `dest_dir` cleanly (removing stale files first, excluding `.git` and build outputs).
pub fn copy_package_tree(src_dir: &Path, dest_dir: &Path) -> Result<(), ManifestError> {
    let root = src_dir.canonicalize().map_err(|e| ManifestError {
        code: "E0150",
        message: format!("failed canonicalizing `{}`: {e}", src_dir.display()),
    })?;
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
    copy_dir_filtered(&root, &root, dest_dir)
}

fn copy_dir_filtered(root: &Path, cur: &Path, dest_root: &Path) -> Result<(), ManifestError> {
    let entries = fs::read_dir(cur).map_err(|e| ManifestError {
        code: "E0150",
        message: format!("failed reading `{}`: {e}", cur.display()),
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
            ".git" | "target" | ".trout-cache" | "vendor" | "trout.lock" | "trout.lock.spec"
        ) {
            continue;
        }
        let rel = path.strip_prefix(root).map_err(|e| ManifestError {
            code: "E0150",
            message: format!("relative path error: {e}"),
        })?;
        let target = dest_root.join(rel);
        if path.is_dir() {
            fs::create_dir_all(&target).map_err(|e| ManifestError {
                code: "E0150",
                message: format!("failed creating `{}`: {e}", target.display()),
            })?;
            copy_dir_filtered(root, &path, dest_root)?;
        } else if name == "trout.toml" || name.ends_with(".tr") || name.ends_with(".alethe") {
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
    }
    Ok(())
}

fn relative_posix(root: &Path, path: &Path) -> Result<String, ManifestError> {
    let rel = path.strip_prefix(root).map_err(|e| ManifestError {
        code: "E0150",
        message: format!("failed computing relative path: {e}"),
    })?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        parts.push(comp.as_os_str().to_string_lossy().into_owned());
    }
    Ok(parts.join("/"))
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
                        "--git-dir",
                        bare.to_str().unwrap_or(""),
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
        if let Some(parent) = bare.parent() {
            fs::create_dir_all(parent).map_err(|e| ManifestError {
                code: "E0161",
                message: format!("failed creating git cache dir: {e}"),
            })?;
        }
        run_git(
            &[
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.symlinks=false",
                "clone",
                "--bare",
                url,
                bare.to_str().unwrap_or(""),
            ],
            None,
        )?;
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
                bare.to_str().unwrap_or(""),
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
                        bare.to_str().unwrap_or(""),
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
                bare.to_str().unwrap_or(""),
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
        let staging = self.cache_dir.join("git").join("checkouts").join(format!(
            ".staging-{}-{}-{}",
            Self::url_hash(url),
            commit,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&staging);
        fs::create_dir_all(&staging).map_err(|e| ManifestError {
            code: "E0161",
            message: format!("failed creating git checkout dir: {e}"),
        })?;
        let index_file = staging.with_extension("idx");
        let _ = fs::remove_file(&index_file);

        let res = run_git(
            &[
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.symlinks=false",
                "--git-dir",
                bare.to_str().unwrap_or(""),
                "--work-tree",
                staging.to_str().unwrap_or(""),
                "checkout",
                "--force",
                commit,
                "--",
                ".",
            ],
            Some(("GIT_INDEX_FILE", index_file.to_str().unwrap_or(""))),
        );
        let _ = fs::remove_file(&index_file);
        if let Err(e) = res {
            let _ = fs::remove_dir_all(&staging);
            return Err(e);
        }

        fs::write(staging.join(".trout-checkout-complete"), commit.as_bytes()).map_err(|e| {
            ManifestError {
                code: "E0161",
                message: format!("failed writing checkout marker: {e}"),
            }
        })?;

        if dest.exists() {
            let _ = fs::remove_dir_all(&staging);
            return Ok(dest);
        }
        if let Err(e) = fs::rename(&staging, &dest) {
            // Concurrent process may have populated `dest` simultaneously
            if dest.join(".trout-checkout-complete").is_file() {
                let _ = fs::remove_dir_all(&staging);
                return Ok(dest);
            }
            let _ = fs::remove_dir_all(&staging);
            return Err(ManifestError {
                code: "E0161",
                message: format!("failed finalizing git checkout `{}`: {e}", dest.display()),
            });
        }
        Ok(dest)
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
        assert!(compute_proof_bundle_hash(&dir).unwrap().is_none());

        // Add proof file -> proof bundle hash present, source hash unchanged
        fs::create_dir_all(dir.join("proofs")).unwrap();
        fs::write(dir.join("proofs/f.alethe"), "(assume h1 (= 0 0))\n").unwrap();
        assert_eq!(compute_tree_merkle_hash(&dir).unwrap(), h1);
        assert!(compute_proof_bundle_hash(&dir).unwrap().is_some());

        // Copy tree to vendor dir -> identical Merkle hash
        let vendor = std::env::temp_dir().join(format!("trout_merkle_copy_{}", std::process::id()));
        let _ = fs::remove_dir_all(&vendor);
        copy_package_tree(&dir, &vendor).unwrap();
        assert_eq!(compute_tree_merkle_hash(&vendor).unwrap(), h1);
        assert_eq!(
            compute_proof_bundle_hash(&vendor).unwrap(),
            compute_proof_bundle_hash(&dir).unwrap()
        );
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
