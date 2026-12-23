//! Unified, deterministic, content-addressed `trout.lock` serializer, parser, and verifier.
//!
//! Pins exact package versions/commits, SHA-256 source-tree Merkle hashes, verified
//! spec closure hashes, optional proof bundle hashes, dependency edges, declarative FFI
//! descriptors, trust status, and root-granted capability sets.

use crate::manifest::ManifestError;
use trout_kernel::Sha256;

pub const LOCKFILE_VERSION: u64 = 1;
pub const LOCKFILE_RESOLVER: &str = "mvs-v1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockedPackage {
    pub name: String,
    pub version: String,
    /// `"workspace"`, `"path"`, or `"git+<url>#<full-commit>"`.
    pub source: String,
    pub path: Option<String>,
    pub rev: Option<String>,
    pub tag: Option<String>,
    pub source_hash: String,
    pub spec_closure_hash: String,
    pub proof_bundle_hash: Option<String>,
    pub allow_effects: Vec<String>,
    pub trusted: bool,
    pub ffi_libs: Vec<String>,
    pub dependencies: Vec<String>,
}

impl LockedPackage {
    pub fn canonicalize(&mut self) {
        self.allow_effects.sort();
        self.allow_effects.dedup();
        self.ffi_libs.sort();
        self.ffi_libs.dedup();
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
            h.update(b"source_hash=");
            h.update(p.source_hash.as_bytes());
            h.update(b"\0");
            h.update(b"spec_closure_hash=");
            h.update(p.spec_closure_hash.as_bytes());
            h.update(b"\0");
            if let Some(pb) = &p.proof_bundle_hash {
                h.update(b"proof_bundle_hash=");
                h.update(pb.as_bytes());
                h.update(b"\0");
            }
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
        out.push_str("# Trout Lockfile v1 (auto-generated — do not edit manually)\n");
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
            out.push_str(&format!(
                "source_hash = \"{}\"\n",
                escape_str(&p.source_hash)
            ));
            out.push_str(&format!(
                "spec_closure_hash = \"{}\"\n",
                escape_str(&p.spec_closure_hash)
            ));
            if let Some(pb) = &p.proof_bundle_hash {
                out.push_str(&format!("proof_bundle_hash = \"{}\"\n", escape_str(pb)));
            }
            out.push_str(&format!(
                "allow_effects = {}\n",
                format_str_array(&p.allow_effects)
            ));
            out.push_str(&format!("trusted = {}\n", p.trusted));
            out.push_str(&format!("ffi_libs = {}\n", format_str_array(&p.ffi_libs)));
            out.push_str(&format!(
                "dependencies = {}\n",
                format_str_array(&p.dependencies)
            ));
        }
        out
    }

    pub fn parse_toml(src: &str) -> Result<Self, ManifestError> {
        let mut version: Option<u64> = None;
        let mut resolver: Option<String> = None;
        let mut lock_hash: Option<String> = None;
        let mut packages: Vec<LockedPackage> = Vec::new();
        let mut current: Option<LockedPackage> = None;

        for (idx, raw) in src.lines().enumerate() {
            let line_no = idx + 1;
            let line = strip_comment(raw).trim();
            if line.is_empty() {
                continue;
            }
            if line == "[[package]]" {
                if let Some(pkg) = current.take() {
                    finalize_locked_pkg(&pkg, line_no)?;
                    packages.push(pkg);
                }
                current = Some(LockedPackage {
                    name: String::new(),
                    version: String::new(),
                    source: String::new(),
                    path: None,
                    rev: None,
                    tag: None,
                    source_hash: String::new(),
                    spec_closure_hash: String::new(),
                    proof_bundle_hash: None,
                    allow_effects: Vec::new(),
                    trusted: false,
                    ffi_libs: Vec::new(),
                    dependencies: Vec::new(),
                });
                continue;
            }
            let (k, v) = line.split_once('=').ok_or_else(|| ManifestError {
                code: "L0201",
                message: format!("trout.lock:{line_no}: expected `key = value`"),
            })?;
            let key = k.trim();
            let val = v.trim();
            if let Some(pkg) = current.as_mut() {
                match key {
                    "name" => pkg.name = parse_str(val, line_no)?,
                    "version" => pkg.version = parse_str(val, line_no)?,
                    "source" => pkg.source = parse_str(val, line_no)?,
                    "path" => pkg.path = Some(parse_str(val, line_no)?),
                    "rev" => pkg.rev = Some(parse_str(val, line_no)?),
                    "tag" => pkg.tag = Some(parse_str(val, line_no)?),
                    "source_hash" => pkg.source_hash = parse_str(val, line_no)?,
                    "spec_closure_hash" => pkg.spec_closure_hash = parse_str(val, line_no)?,
                    "proof_bundle_hash" => pkg.proof_bundle_hash = Some(parse_str(val, line_no)?),
                    "allow_effects" => pkg.allow_effects = parse_str_array(val, line_no)?,
                    "trusted" => {
                        pkg.trusted = val.parse().map_err(|_| ManifestError {
                            code: "L0201",
                            message: format!("trout.lock:{line_no}: invalid bool `{val}`"),
                        })?;
                    }
                    "ffi_libs" => pkg.ffi_libs = parse_str_array(val, line_no)?,
                    "dependencies" => pkg.dependencies = parse_str_array(val, line_no)?,
                    other => {
                        return Err(ManifestError {
                            code: "L0201",
                            message: format!("trout.lock:{line_no}: unknown package key `{other}`"),
                        });
                    }
                }
            } else {
                match key {
                    "version" => {
                        version = Some(val.parse().map_err(|_| ManifestError {
                            code: "L0201",
                            message: format!("trout.lock:{line_no}: invalid lockfile version"),
                        })?);
                    }
                    "resolver" => resolver = Some(parse_str(val, line_no)?),
                    "lock_hash" => lock_hash = Some(parse_str(val, line_no)?),
                    other => {
                        return Err(ManifestError {
                            code: "L0201",
                            message: format!(
                                "trout.lock:{line_no}: unknown top-level key `{other}`"
                            ),
                        });
                    }
                }
            }
        }
        if let Some(pkg) = current.take() {
            finalize_locked_pkg(&pkg, src.lines().count().max(1))?;
            packages.push(pkg);
        }

        let lock = Self {
            version: version.unwrap_or(LOCKFILE_VERSION),
            resolver: resolver.unwrap_or_else(|| LOCKFILE_RESOLVER.to_string()),
            lock_hash: lock_hash.ok_or_else(|| ManifestError {
                code: "L0201",
                message: "trout.lock missing required `lock_hash`".to_string(),
            })?,
            packages,
        };
        lock.verify_lock_hash()?;
        Ok(lock)
    }
}

fn finalize_locked_pkg(pkg: &LockedPackage, line_no: usize) -> Result<(), ManifestError> {
    if pkg.name.is_empty() || pkg.version.is_empty() || pkg.source.is_empty() {
        return Err(ManifestError {
            code: "L0201",
            message: format!(
                "trout.lock:{line_no}: `[[package]]` missing required `name`, `version`, or `source`"
            ),
        });
    }
    Ok(())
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

fn parse_str(val: &str, line: usize) -> Result<String, ManifestError> {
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
            message: format!("trout.lock:{line}: expected quoted string, found `{val}`"),
        })
    }
}

fn parse_str_array(val: &str, line: usize) -> Result<Vec<String>, ManifestError> {
    let trimmed = val.trim();
    if !(trimmed.starts_with('[') && trimmed.ends_with(']')) {
        return Err(ManifestError {
            code: "L0201",
            message: format!("trout.lock:{line}: expected array `[...]`"),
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
                out.push(parse_str(item, line)?);
            }
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    let tail = cur.trim();
    if !tail.is_empty() {
        out.push(parse_str(tail, line)?);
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
                source_hash: "sha256:aaa".into(),
                spec_closure_hash: "sha256:bbb".into(),
                proof_bundle_hash: Some("sha256:ccc".into()),
                allow_effects: vec!["Net".into(), "Clock".into(), "Net".into()],
                trusted: false,
                ffi_libs: vec![],
                dependencies: vec![],
            },
            LockedPackage {
                name: "alpha".into(),
                version: "0.1.0".into(),
                source: "workspace".into(),
                path: Some("alpha".into()),
                rev: None,
                tag: None,
                source_hash: "sha256:111".into(),
                spec_closure_hash: "sha256:222".into(),
                proof_bundle_hash: None,
                allow_effects: vec![],
                trusted: false,
                ffi_libs: vec!["sqlite3".into()],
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
    }
}
