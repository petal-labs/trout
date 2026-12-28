//! Unified, deterministic, content-addressed `trout.lock` serializer, parser, and verifier.
//!
//! Pins exact package versions/commits, SHA-256 source-tree Merkle hashes, verified
//! spec closure hashes, dependency edges, declarative FFI
//! descriptors, trust status, and root-granted capability sets.

use crate::manifest::ManifestError;
use crate::pkg::mvs::RegistryPin;
use std::path::Path;
use trout_core::Sha256;

pub const LOCKFILE_VERSION: u64 = 2;
pub const LOCKFILE_RESOLVER: &str = "mvs-v1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockedPackage {
    pub name: String,
    pub version: String,
    /// `"workspace"`, `"path"`, `"git+<url>#<full-commit>"`, or `"registry+<id>"`.
    pub source: String,
    pub path: Option<String>,
    pub rev: Option<String>,
    pub tag: Option<String>,
    /// Registry id and digests; present exactly for `registry+<id>` sources.
    pub registry: Option<RegistryPin>,
    pub source_hash: String,
    pub spec_closure_hash: String,
    pub allow_effects: Vec<String>,
    pub trusted: bool,
    pub ffi_libs: Vec<String>,
    /// Pinned prebuilt FFI archives as `<ffi name>@<target triple>=<sha256>`, so a changed
    /// archive pin is a lockfile change that has to be reviewed.
    pub ffi_archives: Vec<String>,
    pub dependencies: Vec<String>,
}

impl LockedPackage {
    pub fn canonicalize(&mut self) {
        self.allow_effects.sort();
        self.allow_effects.dedup();
        self.ffi_libs.sort();
        self.ffi_libs.dedup();
        self.ffi_archives.sort();
        self.ffi_archives.dedup();
        self.dependencies.sort();
        self.dependencies.dedup();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lockfile {
    pub version: u64,
    pub resolver: String,
    pub lock_hash: String,
    pub packages: Vec<LockedPackage>,
}

impl Lockfile {
    pub fn from_packages(mut packages: Vec<LockedPackage>) -> Self {
        for p in &mut packages {
            p.canonicalize();
        }
        packages.sort_by(|a, b| {
            (&a.name, &a.version, &a.source).cmp(&(&b.name, &b.version, &b.source))
        });
        let lock_hash = Self::compute_lock_hash(&packages);
        Self {
            version: LOCKFILE_VERSION,
            resolver: LOCKFILE_RESOLVER.to_string(),
            lock_hash,
            packages,
        }
    }

    pub fn compute_lock_hash(packages: &[LockedPackage]) -> String {
        let mut h = Sha256::new();
        h.update(b"trout-lockfile-v1\0");
        h.update(LOCKFILE_RESOLVER.as_bytes());
        h.update(b"\0");
        for p in packages {
            h.update(p.name.as_bytes());
            h.update(b"\0");
            h.update(p.version.as_bytes());
            h.update(b"\0");
            h.update(p.source.as_bytes());
            h.update(b"\0");
            if let Some(path) = &p.path {
                h.update(b"path=");
                h.update(path.as_bytes());
                h.update(b"\0");
            }
            if let Some(rev) = &p.rev {
                h.update(b"rev=");
                h.update(rev.as_bytes());
                h.update(b"\0");
            }
            if let Some(tag) = &p.tag {
                h.update(b"tag=");
                h.update(tag.as_bytes());
                h.update(b"\0");
            }
            if let Some(reg) = &p.registry {
                h.update(b"record_sha256=");
                h.update(reg.record_sha256.as_bytes());
                h.update(b"\0");
                h.update(b"archive_sha256=");
                h.update(reg.archive_sha256.as_bytes());
                h.update(b"\0");
            }
            h.update(b"source_hash=");
            h.update(p.source_hash.as_bytes());
            h.update(b"\0");
            h.update(b"spec_closure_hash=");
            h.update(p.spec_closure_hash.as_bytes());
            h.update(b"\0");
            h.update(if p.trusted {
                b"trusted=1\0"
            } else {
                b"trusted=0\0"
            });
            for eff in &p.allow_effects {
                h.update(b"eff=");
                h.update(eff.as_bytes());
                h.update(b"\0");
            }
            for lib in &p.ffi_libs {
                h.update(b"ffi=");
                h.update(lib.as_bytes());
                h.update(b"\0");
            }
            for pin in &p.ffi_archives {
                h.update(b"ffi_archive=");
                h.update(pin.as_bytes());
                h.update(b"\0");
            }
            for dep in &p.dependencies {
                h.update(b"dep=");
                h.update(dep.as_bytes());
                h.update(b"\0");
            }
            h.update(b"---\n");
        }
        format!("sha256:{}", h.finalize_hex())
    }

    pub fn verify_lock_hash(&self) -> Result<(), ManifestError> {
        let mut sorted = self.packages.clone();
        for p in &mut sorted {
            p.canonicalize();
        }
        sorted.sort_by(|a, b| {
            (&a.name, &a.version, &a.source).cmp(&(&b.name, &b.version, &b.source))
        });
        let expected = Self::compute_lock_hash(&sorted);
        if self.lock_hash != expected {
            return Err(ManifestError {
                code: "L0201",
                message: format!(
                    "trout.lock integrity hash mismatch (expected {expected}, found {}; lockfile may have been tampered with)",
                    self.lock_hash
                ),
            });
        }
        Ok(())
    }

    pub fn find_package(&self, name: &str) -> Option<&LockedPackage> {
        self.packages.iter().find(|p| p.name == name)
    }

    pub fn to_toml(&self) -> String {
        let mut out = String::new();
        out.push_str("# Trout Lockfile v2 (auto-generated — do not edit manually)\n");
        out.push_str(&format!("version = {}\n", self.version));
        out.push_str(&format!("resolver = \"{}\"\n", escape_str(&self.resolver)));
        out.push_str(&format!(
            "lock_hash = \"{}\"\n",
            escape_str(&self.lock_hash)
        ));
        for p in &self.packages {
            out.push_str("\n[[package]]\n");
            out.push_str(&format!("name = \"{}\"\n", escape_str(&p.name)));
            out.push_str(&format!("version = \"{}\"\n", escape_str(&p.version)));
            out.push_str(&format!("source = \"{}\"\n", escape_str(&p.source)));
            if let Some(path) = &p.path {
                out.push_str(&format!("path = \"{}\"\n", escape_str(path)));
            }
            if let Some(rev) = &p.rev {
                out.push_str(&format!("rev = \"{}\"\n", escape_str(rev)));
            }
            if let Some(tag) = &p.tag {
                out.push_str(&format!("tag = \"{}\"\n", escape_str(tag)));
            }
            if let Some(reg) = &p.registry {
                out.push_str(&format!(
                    "record_sha256 = \"{}\"\n",
                    escape_str(&reg.record_sha256)
                ));
                out.push_str(&format!(
                    "archive_sha256 = \"{}\"\n",
                    escape_str(&reg.archive_sha256)
                ));
            }
            out.push_str(&format!(
                "source_hash = \"{}\"\n",
                escape_str(&p.source_hash)
            ));
            out.push_str(&format!(
                "spec_closure_hash = \"{}\"\n",
                escape_str(&p.spec_closure_hash)
            ));
            out.push_str(&format!(
                "allow_effects = {}\n",
                format_str_array(&p.allow_effects)
            ));
            out.push_str(&format!("trusted = {}\n", p.trusted));
            out.push_str(&format!("ffi_libs = {}\n", format_str_array(&p.ffi_libs)));
            if !p.ffi_archives.is_empty() {
                out.push_str(&format!(
                    "ffi_archives = {}\n",
                    format_str_array(&p.ffi_archives)
                ));
            }
            out.push_str(&format!(
                "dependencies = {}\n",
                format_str_array(&p.dependencies)
            ));
        }
        out
    }

    /// Parse a lockfile; diagnostics name it `trout.lock`.
    pub fn parse_toml(src: &str) -> Result<Self, ManifestError> {
        Self::parse_labeled(src, "trout.lock")
    }

    /// Parse the lockfile read from `path`; diagnostics name `path`, so a workspace
    /// member is told which lockfile (the workspace root's) to act on.
    pub fn parse_toml_at(src: &str, path: &Path) -> Result<Self, ManifestError> {
        Self::parse_labeled(src, &path.display().to_string())
    }

    fn parse_labeled(src: &str, label: &str) -> Result<Self, ManifestError> {
        let mut resolver: Option<String> = None;
        let mut lock_hash: Option<String> = None;
        let mut packages: Vec<LockedPackage> = Vec::new();
        let mut current: Option<PendingPackage> = None;

        for (idx, raw) in src.lines().enumerate() {
            let line_no = idx + 1;
            let line = strip_comment(raw).trim();
            if line.is_empty() {
                continue;
            }
            if line == "[[package]]" {
                if let Some(pending) = current.take() {
                    packages.push(pending.finalize(line_no, label)?);
                }
                current = Some(PendingPackage {
                    record_sha256: None,
                    archive_sha256: None,
                    pkg: LockedPackage {
                        name: String::new(),
                        version: String::new(),
                        source: String::new(),
                        path: None,
                        rev: None,
                        tag: None,
                        registry: None,
                        source_hash: String::new(),
                        spec_closure_hash: String::new(),
                        allow_effects: Vec::new(),
                        trusted: false,
                        ffi_libs: Vec::new(),
                        ffi_archives: Vec::new(),
                        dependencies: Vec::new(),
                    },
                });
                continue;
            }
            let (k, v) = line.split_once('=').ok_or_else(|| ManifestError {
                code: "L0201",
                message: format!("{label}:{line_no}: expected `key = value`"),
            })?;
            let key = k.trim();
            let val = v.trim();
            if let Some(pending) = current.as_mut() {
                let pkg = &mut pending.pkg;
                match key {
                    "name" => pkg.name = parse_str(val, line_no, label)?,
                    "version" => pkg.version = parse_str(val, line_no, label)?,
                    "source" => pkg.source = parse_str(val, line_no, label)?,
                    "path" => pkg.path = Some(parse_str(val, line_no, label)?),
                    "rev" => pkg.rev = Some(parse_str(val, line_no, label)?),
                    "tag" => pkg.tag = Some(parse_str(val, line_no, label)?),
                    "record_sha256" => {
                        pending.record_sha256 = Some(parse_str(val, line_no, label)?)
                    }
                    "archive_sha256" => {
                        pending.archive_sha256 = Some(parse_str(val, line_no, label)?)
                    }
                    "source_hash" => pkg.source_hash = parse_str(val, line_no, label)?,
                    "spec_closure_hash" => pkg.spec_closure_hash = parse_str(val, line_no, label)?,
                    "proof_bundle_hash" => {
                        return Err(ManifestError {
                            code: "L0201",
                            message: format!(
                                "{label}:{line_no}: `proof_bundle_hash` is no longer supported; regenerate the lockfile: delete `{label}` and run `trout fetch`"
                            ),
                        });
                    }
                    "allow_effects" => pkg.allow_effects = parse_str_array(val, line_no, label)?,
                    "trusted" => {
                        pkg.trusted = val.parse().map_err(|_| ManifestError {
                            code: "L0201",
                            message: format!("{label}:{line_no}: invalid bool `{val}`"),
                        })?;
                    }
                    "ffi_libs" => pkg.ffi_libs = parse_str_array(val, line_no, label)?,
                    "ffi_archives" => pkg.ffi_archives = parse_str_array(val, line_no, label)?,
                    "dependencies" => pkg.dependencies = parse_str_array(val, line_no, label)?,
                    other => {
                        return Err(ManifestError {
                            code: "L0201",
                            message: format!("{label}:{line_no}: unknown package key `{other}`"),
                        });
                    }
                }
            } else {
                match key {
                    "version" => {
                        let v: u64 = val.parse().map_err(|_| ManifestError {
                            code: "L0201",
                            message: format!("{label}:{line_no}: invalid lockfile version"),
                        })?;
                        if v > LOCKFILE_VERSION {
                            return Err(ManifestError {
                                code: "E0172",
                                message: format!(
                                    "{label}:{line_no}: lockfile version {v} was written by a newer trout (this trout reads versions 1 and {LOCKFILE_VERSION}); upgrade trout to read it"
                                ),
                            });
                        }
                    }
                    "resolver" => resolver = Some(parse_str(val, line_no, label)?),
                    "lock_hash" => lock_hash = Some(parse_str(val, line_no, label)?),
                    other => {
                        return Err(ManifestError {
                            code: "L0201",
                            message: format!("{label}:{line_no}: unknown top-level key `{other}`"),
                        });
                    }
                }
            }
        }
        if let Some(pending) = current.take() {
            packages.push(pending.finalize(src.lines().count().max(1), label)?);
        }

        let lock = Self {
            // Version 1 locks read as-is and are always rewritten as the current version.
            version: LOCKFILE_VERSION,
            resolver: resolver.unwrap_or_else(|| LOCKFILE_RESOLVER.to_string()),
            lock_hash: lock_hash.ok_or_else(|| ManifestError {
                code: "L0201",
                message: format!("{label} missing required `lock_hash`"),
            })?,
            packages,
        };
        lock.verify_lock_hash()?;
        Ok(lock)
    }
}

/// A `[[package]]` table being parsed; the registry digests are folded into
/// `LockedPackage::registry` once the whole table has been read.
struct PendingPackage {
    pkg: LockedPackage,
    record_sha256: Option<String>,
    archive_sha256: Option<String>,
}

impl PendingPackage {
    fn finalize(self, line_no: usize, label: &str) -> Result<LockedPackage, ManifestError> {
        let Self {
            mut pkg,
            record_sha256,
            archive_sha256,
        } = self;
        if pkg.name.is_empty() || pkg.version.is_empty() || pkg.source.is_empty() {
            return Err(ManifestError {
                code: "L0201",
                message: format!(
                    "{label}:{line_no}: `[[package]]` missing required `name`, `version`, or `source`"
                ),
            });
        }
        match pkg.source.strip_prefix("registry+") {
            Some(registry_id) => {
                let digest = |value: Option<String>, key: &str| match value {
                    Some(v) if is_sha256_hex(&v) => Ok(v),
                    Some(v) => Err(ManifestError {
                        code: "E0171",
                        message: format!(
                            "{label}:{line_no}: registry package `{}` has malformed `{key}` `{v}` (expected 64 lowercase hex characters)",
                            pkg.name
                        ),
                    }),
                    None => Err(ManifestError {
                        code: "E0171",
                        message: format!(
                            "{label}:{line_no}: registry package `{}` is missing `{key}`",
                            pkg.name
                        ),
                    }),
                };
                pkg.registry = Some(RegistryPin {
                    registry_id: registry_id.to_string(),
                    record_sha256: digest(record_sha256, "record_sha256")?,
                    archive_sha256: digest(archive_sha256, "archive_sha256")?,
                });
            }
            None if record_sha256.is_some() || archive_sha256.is_some() => {
                return Err(ManifestError {
                    code: "E0171",
                    message: format!(
                        "{label}:{line_no}: package `{}` has registry digests but source `{}` is not `registry+<id>`",
                        pkg.name, pkg.source
                    ),
                });
            }
            None => {}
        }
        Ok(pkg)
    }
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn escape_str(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn format_str_array(items: &[String]) -> String {
    let inner: Vec<String> = items
        .iter()
        .map(|s| format!("\"{}\"", escape_str(s)))
        .collect();
    format!("[{}]", inner.join(", "))
}

fn strip_comment(line: &str) -> &str {
    let mut in_str = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && in_str {
            escaped = true;
        } else if ch == '"' {
            in_str = !in_str;
        } else if ch == '#' && !in_str {
            return &line[..idx];
        }
    }
    line
}

fn parse_str(val: &str, line: usize, label: &str) -> Result<String, ManifestError> {
    let trimmed = val.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('\\') => out.push('\\'),
                    Some('"') => out.push('"'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        Ok(out)
    } else {
        Err(ManifestError {
            code: "L0201",
            message: format!("{label}:{line}: expected quoted string, found `{val}`"),
        })
    }
}

fn parse_str_array(val: &str, line: usize, label: &str) -> Result<Vec<String>, ManifestError> {
    let trimmed = val.trim();
    if !(trimmed.starts_with('[') && trimmed.ends_with(']')) {
        return Err(ManifestError {
            code: "L0201",
            message: format!("{label}:{line}: expected array `[...]`"),
        });
    }
    let inner = trimmed[1..trimmed.len() - 1].trim();
    if inner.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_str = false;
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && in_str {
            cur.push(ch);
            escaped = true;
            continue;
        }
        if ch == '"' {
            in_str = !in_str;
            cur.push(ch);
            continue;
        }
        if ch == ',' && !in_str {
            let item = cur.trim();
            if !item.is_empty() {
                out.push(parse_str(item, line, label)?);
            }
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    let tail = cur.trim();
    if !tail.is_empty() {
        out.push(parse_str(tail, line, label)?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lockfile_round_trips_deterministically_and_rejects_tampering() {
        let lock = Lockfile::from_packages(vec![
            LockedPackage {
                name: "zeta".into(),
                version: "0.2.0".into(),
                source: "git+file:///tmp/zeta#0123456789abcdef0123456789abcdef01234567".into(),
                path: None,
                rev: Some("0123456789abcdef0123456789abcdef01234567".into()),
                tag: Some("v0.2.0".into()),
                registry: None,
                source_hash: "sha256:aaa".into(),
                spec_closure_hash: "sha256:bbb".into(),
                allow_effects: vec!["Net".into(), "Clock".into(), "Net".into()],
                trusted: false,
                ffi_libs: vec![],
                ffi_archives: vec![],
                dependencies: vec![],
            },
            LockedPackage {
                name: "alpha".into(),
                version: "0.1.0".into(),
                source: "workspace".into(),
                path: Some("alpha".into()),
                rev: None,
                tag: None,
                registry: None,
                source_hash: "sha256:111".into(),
                spec_closure_hash: "sha256:222".into(),
                allow_effects: vec![],
                trusted: false,
                ffi_libs: vec!["sqlite3".into()],
                ffi_archives: vec!["sqlite3@aarch64-apple-darwin=".to_string() + &"ab".repeat(32)],
                dependencies: vec!["zeta 0.2.0".into()],
            },
        ]);

        // Deterministic sort: alpha before zeta; allow_effects deduped & sorted
        assert_eq!(lock.packages[0].name, "alpha");
        assert_eq!(lock.packages[1].allow_effects, vec!["Clock", "Net"]);

        let text = lock.to_toml();
        let parsed = Lockfile::parse_toml(&text).unwrap();
        assert_eq!(parsed, lock);

        // Tampering with allow_effects or source_hash MUST fail integrity check
        let tampered = text.replace("allow_effects = []", "allow_effects = [\"Net\"]");
        let err = Lockfile::parse_toml(&tampered).unwrap_err();
        assert_eq!(err.code, "L0201");

        // So does swapping a pinned FFI archive hash.
        let swapped = text.replace(&"ab".repeat(32), &"cd".repeat(32));
        assert_eq!(Lockfile::parse_toml(&swapped).unwrap_err().code, "L0201");
    }
}
