//! Zero-Dependency `trout.toml` Project Manifest Parser & Multi-File Module Resolver.
//!
//! Resolves `use <module.path>` dependencies in deterministic topological order (dependencies
//! before importers), detects missing modules (`E0150`) and cyclic imports (`E0151`),
//! auto-pairs sibling `.spec.tr` files, and supplies `[trust].modules` and `[verify]` policy
//! directly to `trout-check`, `trout-verify`, `trout-cli`, and transitive spec locking.

use crate::lock::VerifierPolicy;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use trout_syntax::{SourceFile, parse_source};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TroutManifest {
    pub package_name: String,
    pub version: String,
    pub entry: String,
    pub rlimit: u64,
    pub strict: bool,
    pub trust_modules: Vec<String>,
}

impl Default for TroutManifest {
    fn default() -> Self {
        Self {
            package_name: "trout_pkg".to_string(),
            version: "0.1.0".to_string(),
            entry: "src/main.tr".to_string(),
            rlimit: VerifierPolicy::default().rlimit,
            strict: true,
            trust_modules: Vec::new(),
        }
    }
}

impl TroutManifest {
    pub fn verifier_policy(&self) -> VerifierPolicy {
        VerifierPolicy {
            rlimit: self.rlimit,
            ..VerifierPolicy::default()
        }
    }

    pub fn parse_toml(src: &str) -> Result<Self, ManifestError> {
        let mut manifest = Self::default();
        let mut section = "";
        for (index, raw) in src.lines().enumerate() {
            let line = strip_toml_comment(raw).trim();
            let number = index + 1;
            if line.is_empty() {
                continue;
            }
            if let Some(header) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                section = header.trim();
                if !matches!(section, "package" | "verify" | "trust") {
                    return Err(manifest_error(
                        number,
                        format!("unknown section [{section}]"),
                    ));
                }
                continue;
            }
            let (key, value) = line
                .split_once('=')
                .ok_or_else(|| manifest_error(number, "expected `key = value`"))?;
            manifest.set_key(section, key.trim(), value.trim(), number)?;
        }
        Ok(manifest)
    }

    fn set_key(
        &mut self,
        section: &str,
        key: &str,
        value: &str,
        line: usize,
    ) -> Result<(), ManifestError> {
        match (section, key) {
            ("package", "name") => self.package_name = parse_toml_string(value, line)?,
            ("package", "version") => self.version = parse_toml_string(value, line)?,
            ("package", "entry") => self.entry = parse_toml_string(value, line)?,
            ("verify", "rlimit") => {
                self.rlimit = value
                    .replace('_', "")
                    .parse()
                    .map_err(|_| manifest_error(line, "invalid integer `rlimit`"))?;
            }
            ("verify", "strict") => {
                self.strict = value
                    .parse()
                    .map_err(|_| manifest_error(line, "`strict` must be `true` or `false`"))?;
            }
            ("trust", "modules") => self.trust_modules = parse_toml_string_array(value, line)?,
            _ => {
                let name = if section.is_empty() {
                    key.into()
                } else {
                    format!("{section}.{key}")
                };
                return Err(manifest_error(line, format!("unknown key `{name}`")));
            }
        }
        Ok(())
    }
}

fn manifest_error(line: usize, message: impl std::fmt::Display) -> ManifestError {
    ManifestError {
        code: "E0149",
        message: format!("trout.toml:{line}: {message}"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestError {
    pub code: &'static str,
    pub message: String,
}

impl std::fmt::Display for ManifestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for ManifestError {}

#[derive(Debug, Clone)]
pub struct ResolvedProject {
    pub manifest: TroutManifest,
    pub root_dir: PathBuf,
    pub files: Vec<(PathBuf, String, SourceFile)>,
}

/// Loads `trout.toml` (accepting either a path to `trout.toml` or a directory containing one)
/// and recursively resolves all local `use` imports in deterministic dependency order.
pub fn resolve_project(manifest_or_dir: &Path) -> Result<ResolvedProject, ManifestError> {
    let manifest_path = if manifest_or_dir.is_dir() {
        manifest_or_dir.join("trout.toml")
    } else {
        manifest_or_dir.to_path_buf()
    };
    let root_dir = manifest_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let toml_src = std::fs::read_to_string(&manifest_path).map_err(|e| ManifestError {
        code: "E0148",
        message: format!("failed reading `{}`: {e}", manifest_path.display()),
    })?;
    let manifest = TroutManifest::parse_toml(&toml_src)?;
    let entry_path = crate::paths::manifest_entry(&root_dir, &manifest.entry);
    let src_root = entry_path
        .parent()
        .unwrap_or(root_dir.as_path())
        .to_path_buf();

    let mut visited: BTreeSet<PathBuf> = BTreeSet::new();
    let mut visiting: Vec<PathBuf> = Vec::new();
    let mut ordered: Vec<(PathBuf, String, SourceFile)> = Vec::new();

    visit_module(
        &entry_path,
        &src_root,
        &root_dir,
        &mut visited,
        &mut visiting,
        &mut ordered,
    )?;

    Ok(ResolvedProject {
        manifest,
        root_dir,
        files: crate::stdlib::link(ordered)?,
    })
}

fn visit_module(
    path: &Path,
    src_root: &Path,
    root_dir: &Path,
    visited: &mut BTreeSet<PathBuf>,
    visiting: &mut Vec<PathBuf>,
    ordered: &mut Vec<(PathBuf, String, SourceFile)>,
) -> Result<(), ManifestError> {
    let canon = path.canonicalize().map_err(|e| ManifestError {
        code: "E0150",
        message: format!("failed resolving module `{}`: {e}", path.display()),
    })?;
    if visited.contains(&canon) {
        return Ok(());
    }
    if let Some(pos) = visiting.iter().position(|p| p == &canon) {
        let mut chain: Vec<String> = visiting[pos..]
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        chain.push(canon.display().to_string());
        return Err(ManifestError {
            code: "E0151",
            message: format!("cyclic module import detected: {}", chain.join(" -> ")),
        });
    }

    let src = std::fs::read_to_string(&canon).map_err(|e| ManifestError {
        code: "E0150",
        message: format!("failed reading module `{}`: {e}", canon.display()),
    })?;
    let ast = parse_source(&src).map_err(|e| ManifestError {
        code: "E0101",
        message: format!(
            "parse error in `{}` ({}): {}",
            canon.display(),
            e.code,
            e.message
        ),
    })?;

    visiting.push(canon.clone());

    // First auto-load sibling `.spec.tr` if present
    if let Some(stem) = canon.file_stem().and_then(|s| s.to_str())
        && !stem.ends_with(".spec")
    {
        let sibling_spec = canon.with_file_name(format!("{stem}.spec.tr"));
        if sibling_spec.exists() && !visited.contains(&sibling_spec) {
            visit_module(
                &sibling_spec,
                src_root,
                root_dir,
                visited,
                visiting,
                ordered,
            )?;
        }
    }

    for imp in &ast.imports {
        let first = imp
            .path
            .segments
            .first()
            .map(|s| s.name.as_str())
            .unwrap_or("");
        // Toolchain imports are linked together after resolving the local graph.
        if first == "std" {
            continue;
        }
        let target = locate_import(&imp.path.display_str(), src_root, root_dir)?;
        visit_module(&target, src_root, root_dir, visited, visiting, ordered)?;
    }

    visiting.pop();
    visited.insert(canon.clone());
    ordered.push((canon, src, ast));
    Ok(())
}

fn locate_import(
    import_path: &str,
    src_root: &Path,
    root_dir: &Path,
) -> Result<PathBuf, ManifestError> {
    let rel_parts: Vec<&str> = import_path
        .split(['.', ':'])
        .filter(|s| !s.is_empty())
        .collect();
    if rel_parts.is_empty() {
        return Err(ManifestError {
            code: "E0150",
            message: format!("empty import path `{import_path}`"),
        });
    }
    let rel = rel_parts.join("/");
    let candidates = [
        src_root.join(format!("{rel}.tr")),
        src_root.join(format!("{rel}/mod.tr")),
        root_dir.join(format!("{rel}.tr")),
        root_dir.join(format!("src/{rel}.tr")),
    ];
    for c in &candidates {
        if c.exists() {
            return Ok(c.clone());
        }
    }
    Err(ManifestError {
        code: "E0150",
        message: format!(
            "unresolved module import `{import_path}` (searched `{}`)",
            candidates[0].display()
        ),
    })
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_str = false;
    for (idx, ch) in line.char_indices() {
        if ch == '"' {
            in_str = !in_str;
        } else if ch == '#' && !in_str {
            return &line[..idx];
        }
    }
    line
}

fn parse_toml_string(val: &str, line: usize) -> Result<String, ManifestError> {
    let trimmed = val.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        Ok(trimmed[1..trimmed.len() - 1].to_string())
    } else {
        Err(ManifestError {
            code: "E0149",
            message: format!("trout.toml:{line}: expected quoted string, found `{val}`"),
        })
    }
}

fn parse_toml_string_array(val: &str, line: usize) -> Result<Vec<String>, ManifestError> {
    let trimmed = val.trim();
    if !(trimmed.starts_with('[') && trimmed.ends_with(']')) {
        return Err(ManifestError {
            code: "E0149",
            message: format!("trout.toml:{line}: expected string array `[...]`"),
        });
    }
    let inner = trimmed[1..trimmed.len() - 1].trim();
    if inner.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for item in inner.split(',') {
        let it = item.trim();
        if !it.is_empty() {
            out.push(parse_toml_string(it, line)?);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unknown_manifest_sections_and_keys_at_their_source_line() {
        for (toml, name, line) in [
            ("# header\n[verifier]\n", "[verifier]", 2),
            (
                "[verify]\nstrict = true\ntimeout_ms = 5000",
                "verify.timeout_ms",
                3,
            ),
            ("[package]\nrlimit = 3", "package.rlimit", 2),
            ("[trust]\nmodule = []", "trust.module", 2),
            ("\nstrict = true", "strict", 2),
            ("[]\n", "[]", 1),
        ] {
            let error = TroutManifest::parse_toml(toml).unwrap_err();
            assert_eq!(error.code, "E0149");
            assert!(error.message.contains(&format!("trout.toml:{line}:")));
            assert!(error.message.contains(name), "{error}");
        }
    }

    #[test]
    fn parses_trout_toml_manifest_and_detects_cycles_and_missing_imports() {
        let toml = r#"
[package]
name = "demo_svc"
version = "0.1.0"
entry = "src/main.tr"

[verify]
rlimit = 250_000
strict = true

[trust]
modules = ["src/ffi_sqlite.tr", "src/ffi_tls.tr"]
"#;
        let m = TroutManifest::parse_toml(toml).expect("valid toml");
        assert_eq!(m.package_name, "demo_svc");
        assert_eq!(m.rlimit, 250_000);
        assert!(m.strict);
        assert_eq!(m.trust_modules, vec!["src/ffi_sqlite.tr", "src/ffi_tls.tr"]);

        // Test cyclic import detection (E0151)
        let tmp = std::env::temp_dir().join(format!("trout_cycle_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("src")).unwrap();
        std::fs::write(
            tmp.join("trout.toml"),
            "[package]\nname = \"cyc\"\nentry = \"src/a.tr\"\n",
        )
        .unwrap();
        std::fs::write(tmp.join("src/a.tr"), "use b\nfn fa() -> i64 { 1 }\n").unwrap();
        std::fs::write(tmp.join("src/b.tr"), "use a\nfn fb() -> i64 { 2 }\n").unwrap();
        let err = resolve_project(&tmp).unwrap_err();
        assert_eq!(err.code, "E0151");

        // Test missing module detection (E0150)
        std::fs::write(
            tmp.join("src/a.tr"),
            "use nonexistent\nfn fa() -> i64 { 1 }\n",
        )
        .unwrap();
        let err2 = resolve_project(&tmp).unwrap_err();
        assert_eq!(err2.code, "E0150");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
