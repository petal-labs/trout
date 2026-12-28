//! Zero-Dependency `trout.toml` Project & Workspace Manifest Parser and Module Resolver.
//!
//! Supports `[package]`, `[workspace]`, `[workspace.dependencies]`, `[dependencies]`,
//! `[dev-dependencies]`, `[capabilities]`, `[verify]`, `[trust]`, and declarative `[ffi.<name>]`.
//! Strictly rejects unknown sections/keys (`E0149`), floating git branches (`E0160`), and
//! arbitrary compile-time build scripts (`E0163`).

use crate::lock::VerifierPolicy;
use crate::pkg::semver::{SemVer, VersionReq};
use crate::pkg::{Lockfile, PackagePolicy, ResolveOptions, ResolvedPackage};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use trout_syntax::{SourceFile, parse_source};

/// Ambient side-effect capabilities denied by default for all dependency packages.
pub const AMBIENT_EFFECTS: &[&str] = &[
    "Mem", "IO", "FS", "Net", "Env", "Clock", "Rand", "FFI", "Async", "Process", "Thread",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DependencySource {
    Path(String),
    Git {
        url: String,
        rev: Option<String>,
        tag: Option<String>,
    },
    Workspace,
    /// A package from a registry, identified by registry id (only `trout:public` today).
    Registry {
        registry_id: String,
    },
}

/// The id of the public Trout registry, the only registry a dependency may name.
pub const PUBLIC_REGISTRY_ID: &str = "trout:public";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DependencySpec {
    pub alias: String,
    pub package: Option<String>,
    pub version: Option<String>,
    pub source: DependencySource,
    pub allow_effects: Vec<String>,
    pub line: usize,
}

impl DependencySpec {
    pub fn target_package_name(&self) -> &str {
        self.package.as_deref().unwrap_or(&self.alias)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceConfig {
    pub members: Vec<String>,
    pub dependencies: BTreeMap<String, DependencySpec>,
}

/// A prebuilt library for one target triple, declared as `[ffi.<name>.<triple>]`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FfiTargetDescriptor {
    /// Package-relative path of the prebuilt static archive.
    pub archive: Option<String>,
    /// Lowercase hex SHA-256 of `archive`, verified before every link.
    pub sha256: Option<String>,
    /// Platform frameworks (e.g. `Metal`), linked as `-framework <name>`.
    pub frameworks: Vec<String>,
    /// System libraries, linked as `-l<name>`.
    pub libs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfiLibDescriptor {
    pub name: String,
    pub lib: String,
    pub kind: String,
    pub header: Option<String>,
    pub sha256: Option<String>,
    pub targets: BTreeMap<String, FfiTargetDescriptor>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TroutManifest {
    pub has_package: bool,
    pub package_name: String,
    pub version: String,
    pub entry: String,
    pub entry_explicit: bool,
    pub rlimit: u64,
    pub strict: bool,
    pub trust_modules: Vec<String>,
    pub trust_packages: Vec<String>,
    pub trust_unverified: Vec<String>,
    pub trust_ffi: Vec<String>,
    pub workspace: Option<WorkspaceConfig>,
    pub dependencies: BTreeMap<String, DependencySpec>,
    pub dev_dependencies: BTreeMap<String, DependencySpec>,
    pub capabilities: BTreeMap<String, Vec<String>>,
    pub ffi_libs: BTreeMap<String, FfiLibDescriptor>,
}

impl Default for TroutManifest {
    fn default() -> Self {
        Self {
            has_package: false,
            package_name: "trout_pkg".to_string(),
            version: "0.1.0".to_string(),
            entry: "src/main.tr".to_string(),
            entry_explicit: false,
            rlimit: VerifierPolicy::default().rlimit,
            strict: true,
            trust_modules: Vec::new(),
            trust_packages: Vec::new(),
            trust_unverified: Vec::new(),
            trust_ffi: Vec::new(),
            workspace: None,
            dependencies: BTreeMap::new(),
            dev_dependencies: BTreeMap::new(),
            capabilities: BTreeMap::new(),
            ffi_libs: BTreeMap::new(),
        }
    }
}

#[derive(Default)]
struct RawDepBuilder {
    alias: String,
    line: usize,
    package: Option<String>,
    version: Option<String>,
    path: Option<String>,
    git: Option<String>,
    rev: Option<String>,
    tag: Option<String>,
    workspace: bool,
    registry: Option<String>,
    allow_effects: Vec<String>,
}

impl RawDepBuilder {
    fn finalize(self) -> Result<DependencySpec, ManifestError> {
        if let Some(ver) = &self.version {
            VersionReq::parse(ver).map_err(|e| manifest_error(self.line, e))?;
        }
        let source_count = usize::from(self.path.is_some())
            + usize::from(self.git.is_some())
            + usize::from(self.workspace);
        if source_count > 1 {
            return Err(manifest_error(
                self.line,
                format!(
                    "dependency `{}` cannot combine `path`, `git`, and `workspace`",
                    self.alias
                ),
            ));
        }
        if let Some(reg) = &self.registry {
            if source_count > 0 {
                return Err(manifest_error(
                    self.line,
                    format!(
                        "dependency `{}` cannot combine `registry` with `path`, `git`, or `workspace`",
                        self.alias
                    ),
                ));
            }
            if reg != PUBLIC_REGISTRY_ID {
                return Err(ManifestError {
                    code: "E0170",
                    message: format!(
                        "trout.toml:{}: dependency `{}` names registry `{reg}`; only {PUBLIC_REGISTRY_ID} is supported",
                        self.line, self.alias
                    ),
                });
            }
        }
        if self.rev.is_some() && self.tag.is_some() {
            return Err(manifest_error(
                self.line,
                format!(
                    "dependency `{}` cannot specify both `rev` and `tag`",
                    self.alias
                ),
            ));
        }
        if (self.rev.is_some() || self.tag.is_some()) && self.git.is_none() {
            return Err(manifest_error(
                self.line,
                format!(
                    "dependency `{}` specifies `rev`/`tag` without `git`",
                    self.alias
                ),
            ));
        }
        let source = if let Some(p) = self.path {
            DependencySource::Path(p)
        } else if let Some(url) = self.git {
            if self.rev.is_none() && self.tag.is_none() && self.version.is_none() {
                return Err(ManifestError {
                    code: "E0160",
                    message: format!(
                        "trout.toml:{}: git dependency `{}` must pin `rev`, `tag`, or SemVer `version`",
                        self.line, self.alias
                    ),
                });
            }
            DependencySource::Git {
                url,
                rev: self.rev,
                tag: self.tag,
            }
        } else if self.workspace {
            DependencySource::Workspace
        } else if self.version.is_some() {
            DependencySource::Registry {
                registry_id: PUBLIC_REGISTRY_ID.to_string(),
            }
        } else {
            return Err(manifest_error(
                self.line,
                format!(
                    "dependency `{}` requires a `path`, pinned `git`, `workspace = true`, or `version`",
                    self.alias
                ),
            ));
        };
        Ok(DependencySpec {
            alias: self.alias,
            package: self.package,
            version: self.version,
            source,
            allow_effects: self.allow_effects,
            line: self.line,
        })
    }
}

#[derive(Default)]
struct RawFfiBuilder {
    name: String,
    line: usize,
    lib: Option<String>,
    kind: Option<String>,
    header: Option<String>,
    sha256: Option<String>,
    targets: BTreeMap<String, (usize, FfiTargetDescriptor)>,
}

fn ffi_token_ok(t: &str, extra: &[char]) -> bool {
    !t.is_empty()
        && !t.starts_with('-')
        && t.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || extra.contains(&c))
}

impl RawFfiBuilder {
    fn finalize(self) -> Result<FfiLibDescriptor, ManifestError> {
        let lib = self.lib.ok_or_else(|| {
            manifest_error(
                self.line,
                format!(
                    "`[ffi.{}]` requires a declarative `lib = \"...\"` name",
                    self.name
                ),
            )
        })?;
        if lib.is_empty()
            || lib.starts_with('-')
            || !lib
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        {
            return Err(manifest_error(
                self.line,
                format!(
                    "invalid declarative C library name `{lib}` in `[ffi.{}]`",
                    self.name
                ),
            ));
        }
        let kind = self.kind.unwrap_or_else(|| "dylib".to_string());
        if !matches!(kind.as_str(), "dylib" | "static") {
            return Err(manifest_error(
                self.line,
                format!(
                    "`[ffi.{}].kind` must be `\"dylib\"` or `\"static\"`",
                    self.name
                ),
            ));
        }
        if let Some(h) = &self.header
            && (h.is_empty()
                || Path::new(h).is_absolute()
                || h.split(['/', '\\']).any(|s| s == ".."))
        {
            return Err(manifest_error(
                self.line,
                format!(
                    "`[ffi.{}].header` must be a relative path inside the package",
                    self.name
                ),
            ));
        }
        let mut targets = BTreeMap::new();
        for (triple, (line, t)) in self.targets {
            let bad =
                |msg: String| manifest_error(line, format!("`[ffi.{}.{triple}]` {msg}", self.name));
            if let Some(a) = &t.archive {
                if a.is_empty()
                    || Path::new(a).is_absolute()
                    || a.split(['/', '\\']).any(|s| s == "..")
                {
                    return Err(bad(
                        "`archive` must be a relative path inside the package".into()
                    ));
                }
                match &t.sha256 {
                    Some(h) if h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit()) => {}
                    _ => {
                        return Err(bad(
                            "with `archive` requires a 64-digit hex `sha256` pin".into()
                        ));
                    }
                }
            } else if t.sha256.is_some() {
                return Err(bad("`sha256` requires `archive`".into()));
            }
            if let Some(f) = t.frameworks.iter().find(|f| !ffi_token_ok(f, &[])) {
                return Err(bad(format!("invalid framework name `{f}`")));
            }
            if let Some(l) = t.libs.iter().find(|l| !ffi_token_ok(l, &['-', '.', '+'])) {
                return Err(bad(format!("invalid system library name `{l}`")));
            }
            targets.insert(
                triple,
                FfiTargetDescriptor {
                    sha256: t.sha256.as_ref().map(|h| h.to_ascii_lowercase()),
                    ..t
                },
            );
        }
        Ok(FfiLibDescriptor {
            name: self.name,
            lib,
            kind,
            header: self.header,
            sha256: self.sha256,
            targets,
        })
    }
}

impl TroutManifest {
    pub fn verifier_policy(&self) -> VerifierPolicy {
        VerifierPolicy {
            rlimit: self.rlimit,
            ..VerifierPolicy::default()
        }
    }

    pub fn is_ambient_effect(name: &str) -> bool {
        AMBIENT_EFFECTS.contains(&name)
    }

    /// Returns the canonical `[trust]` entries for `trout.lock.spec`.
    /// When only `[trust].modules` is used, returns the exact legacy list verbatim so existing
    /// `trout.lock.spec` hashes remain byte-for-byte identical.
    pub fn effective_trust_entries(&self) -> Vec<String> {
        let mut out = self.trust_modules.clone();
        for p in &self.trust_packages {
            out.push(format!("pkg:{p}"));
        }
        for u in &self.trust_unverified {
            out.push(format!("unverified:{u}"));
        }
        for f in &self.trust_ffi {
            out.push(format!("ffi:{f}"));
        }
        if !self.trust_packages.is_empty()
            || !self.trust_unverified.is_empty()
            || !self.trust_ffi.is_empty()
        {
            out.sort();
            out.dedup();
        }
        out
    }

    /// Resolves the package entry `.tr` file, defaulting to `src/main.tr` or `src/lib.tr`.
    pub fn resolved_entry_path(&self, root_dir: &Path) -> PathBuf {
        if self.entry_explicit {
            return crate::paths::manifest_entry(root_dir, &self.entry);
        }
        let main_p = crate::paths::manifest_entry(root_dir, "src/main.tr");
        if main_p.exists() {
            return main_p;
        }
        let lib_p = crate::paths::manifest_entry(root_dir, "src/lib.tr");
        if lib_p.exists() {
            return lib_p;
        }
        main_p
    }

    pub fn has_dependencies(&self) -> bool {
        !self.dependencies.is_empty()
            || !self.dev_dependencies.is_empty()
            || self.workspace.is_some()
    }

    pub fn parse_toml(src: &str) -> Result<Self, ManifestError> {
        let mut manifest = Self::default();
        let mut section = String::new();
        let mut pending_deps: BTreeMap<(String, String), RawDepBuilder> = BTreeMap::new();
        let mut pending_ffi: BTreeMap<String, RawFfiBuilder> = BTreeMap::new();

        let statements = collect_logical_lines(src)?;
        let mut seen_keys: BTreeSet<(String, String)> = BTreeSet::new();
        let mut seen_tables: BTreeSet<String> = BTreeSet::new();
        for (line_no, line) in statements {
            if let Some(header) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                let hdr = normalize_header(header.trim(), line_no)?;
                let hdr = hdr.as_str();
                validate_section_header(hdr, line_no)?;
                if !seen_tables.insert(hdr.to_string()) {
                    return Err(manifest_error(line_no, format!("duplicate table [{hdr}]")));
                }
                section = hdr.to_string();
                match hdr {
                    "package" => manifest.has_package = true,
                    "workspace" | "workspace.dependencies" => {
                        manifest
                            .workspace
                            .get_or_insert_with(WorkspaceConfig::default);
                    }
                    _ => {
                        if let Some(rest) = hdr.strip_prefix("dependencies.") {
                            ensure_subtable_dep(&mut pending_deps, "dependencies", rest, line_no)?;
                        } else if let Some(rest) = hdr.strip_prefix("dev-dependencies.") {
                            ensure_subtable_dep(
                                &mut pending_deps,
                                "dev-dependencies",
                                rest,
                                line_no,
                            )?;
                        } else if let Some(rest) = hdr.strip_prefix("workspace.dependencies.") {
                            manifest
                                .workspace
                                .get_or_insert_with(WorkspaceConfig::default);
                            ensure_subtable_dep(
                                &mut pending_deps,
                                "workspace.dependencies",
                                rest,
                                line_no,
                            )?;
                        } else if let Some(rest) = hdr.strip_prefix("ffi.") {
                            let rest = rest.trim();
                            if let Some((name, triple)) = rest.split_once('.') {
                                let name = name.trim();
                                let triple = triple.trim();
                                if triple.contains('.') || !ffi_token_ok(triple, &['-']) {
                                    return Err(manifest_error(
                                        line_no,
                                        format!("invalid section [{hdr}]"),
                                    ));
                                }
                                let Some(b) = pending_ffi.get_mut(name) else {
                                    return Err(manifest_error(
                                        line_no,
                                        format!("`[{hdr}]` requires a preceding `[ffi.{name}]`"),
                                    ));
                                };
                                b.targets.insert(
                                    triple.to_string(),
                                    (line_no, FfiTargetDescriptor::default()),
                                );
                                continue;
                            }
                            let name = rest;
                            if name.is_empty() {
                                return Err(manifest_error(
                                    line_no,
                                    format!("invalid section [{hdr}]"),
                                ));
                            }
                            if pending_ffi.contains_key(name) {
                                return Err(manifest_error(
                                    line_no,
                                    format!("duplicate table [ffi.{name}]"),
                                ));
                            }
                            pending_ffi.insert(
                                name.to_string(),
                                RawFfiBuilder {
                                    name: name.to_string(),
                                    line: line_no,
                                    ..RawFfiBuilder::default()
                                },
                            );
                        }
                    }
                }
                continue;
            }
            let (key, value) = line
                .split_once('=')
                .ok_or_else(|| manifest_error(line_no, "expected `key = value`"))?;
            // `"k"`, `'k'` and `k` are one key, as in TOML.
            let key = toml_key(key, line_no)?;
            let key = key.as_str();
            let value = value.trim();
            if !seen_keys.insert((section.clone(), key.to_string())) {
                let table = if section.is_empty() {
                    "the top level".to_string()
                } else {
                    format!("[{section}]")
                };
                return Err(manifest_error(
                    line_no,
                    format!("duplicate key `{key}` in {table}"),
                ));
            }

            if let Some(alias) = section.strip_prefix("dependencies.") {
                let b = pending_deps
                    .get_mut(&("dependencies".to_string(), alias.trim().to_string()))
                    .expect("registered subtable");
                set_dep_field(b, key, value, line_no)?;
            } else if let Some(alias) = section.strip_prefix("dev-dependencies.") {
                let b = pending_deps
                    .get_mut(&("dev-dependencies".to_string(), alias.trim().to_string()))
                    .expect("registered subtable");
                set_dep_field(b, key, value, line_no)?;
            } else if let Some(alias) = section.strip_prefix("workspace.dependencies.") {
                let b = pending_deps
                    .get_mut(&(
                        "workspace.dependencies".to_string(),
                        alias.trim().to_string(),
                    ))
                    .expect("registered subtable");
                set_dep_field(b, key, value, line_no)?;
            } else if let Some(ffi_name) = section.strip_prefix("ffi.") {
                if let Some((name, triple)) = ffi_name.split_once('.') {
                    let b = pending_ffi
                        .get_mut(name.trim())
                        .expect("registered ffi table");
                    set_ffi_target_field(b, triple.trim(), key, value, line_no)?;
                } else {
                    let b = pending_ffi
                        .get_mut(ffi_name.trim())
                        .expect("registered ffi table");
                    set_ffi_field(b, key, value, line_no)?;
                }
            } else {
                manifest.set_key(&section, key, value, line_no)?;
            }
        }

        for ((sec, alias), builder) in pending_deps {
            let spec = builder.finalize()?;
            let map = match sec.as_str() {
                "dependencies" => &mut manifest.dependencies,
                "dev-dependencies" => &mut manifest.dev_dependencies,
                "workspace.dependencies" => {
                    &mut manifest
                        .workspace
                        .get_or_insert_with(WorkspaceConfig::default)
                        .dependencies
                }
                _ => unreachable!(),
            };
            if map.insert(alias.clone(), spec).is_some() {
                return Err(manifest_error(
                    1,
                    format!("duplicate dependency `{alias}` in `[{sec}]`"),
                ));
            }
        }
        for (name, builder) in pending_ffi {
            let desc = builder.finalize()?;
            manifest.ffi_libs.insert(name, desc);
        }
        manifest.validate_package_names()?;

        Ok(manifest)
    }

    /// E0149 unless the package name and every dependency's alias and target package name
    /// are [`valid_package_name`]s: they name directories (`vendor/<name>-<version>/`).
    fn validate_package_names(&self) -> Result<(), ManifestError> {
        if let Err(why) = valid_package_name(&self.package_name) {
            return Err(ManifestError {
                code: "E0149",
                message: format!(
                    "trout.toml: invalid `[package] name` `{}`: {why}",
                    self.package_name
                ),
            });
        }
        let ws = self.workspace.as_ref().map(|w| &w.dependencies);
        let all = [Some(&self.dependencies), Some(&self.dev_dependencies), ws];
        for spec in all.into_iter().flatten().flat_map(|d| d.values()) {
            for (what, name) in [
                ("alias", spec.alias.as_str()),
                ("package", spec.target_package_name()),
            ] {
                if let Err(why) = valid_package_name(name) {
                    return Err(manifest_error(
                        spec.line,
                        format!("invalid dependency {what} `{name}`: {why}"),
                    ));
                }
            }
        }
        Ok(())
    }

    fn set_key(
        &mut self,
        section: &str,
        key: &str,
        value: &str,
        line: usize,
    ) -> Result<(), ManifestError> {
        if matches!(
            (section, key),
            (
                "package",
                "build" | "build_script" | "postinstall" | "preinstall"
            )
        ) {
            return Err(ManifestError {
                code: "E0163",
                message: format!(
                    "trout.toml:{line}: arbitrary build scripts (`{section}.{key}`) are forbidden in Trout; use declarative `[ffi]` descriptors gated by root `[trust]`"
                ),
            });
        }
        match (section, key) {
            ("package", "name") => self.package_name = parse_toml_string(value, line)?,
            ("package", "version") => {
                let ver = parse_toml_string(value, line)?;
                SemVer::parse(&ver).map_err(|e| manifest_error(line, e))?;
                self.version = ver;
            }
            ("package", "entry") => {
                self.entry = parse_toml_string(value, line)?;
                self.entry_explicit = true;
            }
            ("workspace", "members") => {
                let members = parse_toml_string_array(value, line)?;
                for m in &members {
                    if m.is_empty()
                        || Path::new(m).is_absolute()
                        || m.split(['/', '\\']).any(|s| s == "..")
                    {
                        return Err(manifest_error(
                            line,
                            format!(
                                "workspace member `{m}` must be a relative path inside the workspace"
                            ),
                        ));
                    }
                }
                self.workspace
                    .get_or_insert_with(WorkspaceConfig::default)
                    .members = members;
            }
            ("dependencies", alias) => {
                let spec = parse_inline_dep(alias, value, line)?;
                if self.dependencies.insert(alias.to_string(), spec).is_some() {
                    return Err(manifest_error(
                        line,
                        format!("duplicate dependency `{alias}` in `[dependencies]`"),
                    ));
                }
            }
            ("dev-dependencies", alias) => {
                let spec = parse_inline_dep(alias, value, line)?;
                if self
                    .dev_dependencies
                    .insert(alias.to_string(), spec)
                    .is_some()
                {
                    return Err(manifest_error(
                        line,
                        format!("duplicate dependency `{alias}` in `[dev-dependencies]`"),
                    ));
                }
            }
            ("workspace.dependencies", alias) => {
                let spec = parse_inline_dep(alias, value, line)?;
                let ws = self.workspace.get_or_insert_with(WorkspaceConfig::default);
                if ws.dependencies.insert(alias.to_string(), spec).is_some() {
                    return Err(manifest_error(
                        line,
                        format!("duplicate dependency `{alias}` in `[workspace.dependencies]`"),
                    ));
                }
            }
            ("capabilities", pkg) => {
                let effs = parse_effect_list(value, line)?;
                self.capabilities.insert(pkg.to_string(), effs);
            }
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
            ("trust", "packages") => self.trust_packages = parse_toml_string_array(value, line)?,
            ("trust", "unverified") => {
                self.trust_unverified = parse_toml_string_array(value, line)?
            }
            ("trust", "ffi") => self.trust_ffi = parse_toml_string_array(value, line)?,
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

fn validate_section_header(hdr: &str, line: usize) -> Result<(), ManifestError> {
    if matches!(hdr, "build" | "scripts" | "build-dependencies") {
        return Err(ManifestError {
            code: "E0163",
            message: format!(
                "trout.toml:{line}: arbitrary build script section `[{hdr}]` is forbidden in Trout"
            ),
        });
    }
    let valid = matches!(
        hdr,
        "package"
            | "workspace"
            | "workspace.dependencies"
            | "dependencies"
            | "dev-dependencies"
            | "capabilities"
            | "verify"
            | "trust"
    ) || hdr.starts_with("dependencies.")
        || hdr.starts_with("dev-dependencies.")
        || hdr.starts_with("workspace.dependencies.")
        || hdr.starts_with("ffi.");
    if !valid {
        return Err(manifest_error(line, format!("unknown section [{hdr}]")));
    }
    Ok(())
}

/// A TOML key without its quotes: `"k"` (a basic string, escapes decoded), `'k'` (a
/// literal string) or the bare `k` all name the same key.
fn toml_key(raw: &str, line: usize) -> Result<String, ManifestError> {
    let raw = raw.trim();
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        return parse_toml_string(raw, line);
    }
    if raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\'') {
        return Ok(raw[1..raw.len() - 1].to_string());
    }
    Ok(raw.to_string())
}

/// The canonical name of a section header: a subtable's last segment trimmed and unquoted,
/// so `[dependencies."foo"]` and `[dependencies. foo ]` name the same subtable as
/// `[dependencies.foo]`. Duplicate-table detection, duplicate-key detection and the
/// pending builders are all keyed on this name.
fn normalize_header(hdr: &str, line: usize) -> Result<String, ManifestError> {
    for prefix in [
        "workspace.dependencies.",
        "dev-dependencies.",
        "dependencies.",
        "ffi.",
    ] {
        if let Some(rest) = hdr.strip_prefix(prefix) {
            return Ok(format!("{prefix}{}", toml_key(rest, line)?));
        }
    }
    Ok(hdr.to_string())
}

fn ensure_subtable_dep(
    pending: &mut BTreeMap<(String, String), RawDepBuilder>,
    section: &str,
    rest: &str,
    line: usize,
) -> Result<(), ManifestError> {
    let alias = rest.trim();
    if alias.is_empty() || alias.contains('.') {
        return Err(manifest_error(
            line,
            format!("invalid dependency section [{section}.{rest}]"),
        ));
    }
    let key = (section.to_string(), alias.to_string());
    if pending.contains_key(&key) {
        return Err(manifest_error(
            line,
            format!("duplicate table [{section}.{alias}]"),
        ));
    }
    pending.insert(
        key,
        RawDepBuilder {
            alias: alias.to_string(),
            line,
            ..RawDepBuilder::default()
        },
    );
    Ok(())
}

fn parse_inline_dep(
    alias: &str,
    value: &str,
    line: usize,
) -> Result<DependencySpec, ManifestError> {
    let trimmed = value.trim();
    // Forward-compatible shorthand: `foo = "1.2.0"`
    if trimmed.starts_with('"') {
        let ver = parse_toml_string(trimmed, line)?;
        VersionReq::parse(&ver).map_err(|e| manifest_error(line, e))?;
        return Ok(DependencySpec {
            alias: alias.to_string(),
            package: None,
            version: Some(ver),
            source: DependencySource::Registry {
                registry_id: PUBLIC_REGISTRY_ID.to_string(),
            },
            allow_effects: Vec::new(),
            line,
        });
    }
    if !(trimmed.starts_with('{') && trimmed.ends_with('}')) {
        return Err(manifest_error(
            line,
            format!("expected inline table `{{ ... }}` or version string for dependency `{alias}`"),
        ));
    }
    let inner = trimmed[1..trimmed.len() - 1].trim();
    let mut builder = RawDepBuilder {
        alias: alias.to_string(),
        line,
        ..RawDepBuilder::default()
    };
    if !inner.is_empty() {
        for part in split_top_level_commas(inner) {
            let entry = part.trim();
            if entry.is_empty() {
                continue;
            }
            let (k, v) = entry.split_once('=').ok_or_else(|| {
                manifest_error(line, format!("expected `key = value` in `{alias}`"))
            })?;
            set_dep_field(&mut builder, k.trim(), v.trim(), line)?;
        }
    }
    builder.finalize()
}

fn set_dep_field(
    b: &mut RawDepBuilder,
    key: &str,
    value: &str,
    line: usize,
) -> Result<(), ManifestError> {
    match key {
        "package" => b.package = Some(parse_toml_string(value, line)?),
        "version" => b.version = Some(parse_toml_string(value, line)?),
        "path" => b.path = Some(parse_toml_string(value, line)?),
        "git" => b.git = Some(parse_toml_string(value, line)?),
        "rev" => b.rev = Some(parse_toml_string(value, line)?),
        "tag" => b.tag = Some(parse_toml_string(value, line)?),
        "registry" => b.registry = Some(parse_toml_string(value, line)?),
        "workspace" => {
            b.workspace = value
                .parse()
                .map_err(|_| manifest_error(line, "`workspace` must be `true` or `false`"))?;
        }
        "allow_effects" => b.allow_effects = parse_effect_list(value, line)?,
        "branch" => {
            return Err(ManifestError {
                code: "E0160",
                message: format!(
                    "trout.toml:{line}: floating git `branch` is forbidden for `{}`; pin `rev`, `tag`, or SemVer `version`",
                    b.alias
                ),
            });
        }
        "build" | "build_script" | "postinstall" | "preinstall" => {
            return Err(ManifestError {
                code: "E0163",
                message: format!(
                    "trout.toml:{line}: build script key `{key}` is forbidden for dependency `{}`",
                    b.alias
                ),
            });
        }
        other => {
            return Err(manifest_error(
                line,
                format!("unknown dependency key `{}.{other}`", b.alias),
            ));
        }
    }
    Ok(())
}

fn set_ffi_field(
    b: &mut RawFfiBuilder,
    key: &str,
    value: &str,
    line: usize,
) -> Result<(), ManifestError> {
    match key {
        "lib" => b.lib = Some(parse_toml_string(value, line)?),
        "kind" => b.kind = Some(parse_toml_string(value, line)?),
        "header" => b.header = Some(parse_toml_string(value, line)?),
        "sha256" => b.sha256 = Some(parse_toml_string(value, line)?),
        other => {
            return Err(manifest_error(
                line,
                format!("unknown key `ffi.{}.{other}`", b.name),
            ));
        }
    }
    Ok(())
}

fn set_ffi_target_field(
    b: &mut RawFfiBuilder,
    triple: &str,
    key: &str,
    value: &str,
    line: usize,
) -> Result<(), ManifestError> {
    let t = &mut b
        .targets
        .get_mut(triple)
        .expect("registered target table")
        .1;
    match key {
        "archive" => t.archive = Some(parse_toml_string(value, line)?),
        "sha256" => t.sha256 = Some(parse_toml_string(value, line)?),
        "frameworks" => t.frameworks = parse_toml_string_array(value, line)?,
        "libs" => t.libs = parse_toml_string_array(value, line)?,
        other => {
            return Err(manifest_error(
                line,
                format!("unknown key `ffi.{}.{triple}.{other}`", b.name),
            ));
        }
    }
    Ok(())
}

fn parse_effect_list(val: &str, line: usize) -> Result<Vec<String>, ManifestError> {
    let mut effs = parse_toml_string_array(val, line)?;
    for eff in &effs {
        if eff != "Alloc" && !AMBIENT_EFFECTS.contains(&eff.as_str()) {
            return Err(manifest_error(
                line,
                format!(
                    "unknown effect `{eff}` in capability grant (expected one of {})",
                    AMBIENT_EFFECTS.join(", ")
                ),
            ));
        }
    }
    effs.sort();
    effs.dedup();
    Ok(effs)
}

fn collect_logical_lines(src: &str) -> Result<Vec<(usize, String)>, ManifestError> {
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut start_line = 0usize;
    let mut bracket_depth: i32 = 0;
    let mut brace_depth: i32 = 0;

    for (index, raw) in src.lines().enumerate() {
        let number = index + 1;
        let stripped = strip_toml_comment(raw).trim();
        if stripped.is_empty() && buf.is_empty() {
            continue;
        }
        if buf.is_empty() {
            // Section headers start with `[` and end with `]` and contain no `=`.
            if stripped.starts_with('[') && stripped.ends_with(']') && !stripped.contains('=') {
                out.push((number, stripped.to_string()));
                continue;
            }
            start_line = number;
        } else if !stripped.is_empty() {
            buf.push(' ');
        }
        buf.push_str(stripped);
        update_delimiters(stripped, &mut bracket_depth, &mut brace_depth);
        if bracket_depth <= 0 && brace_depth <= 0 {
            out.push((start_line, std::mem::take(&mut buf)));
            bracket_depth = 0;
            brace_depth = 0;
        }
    }
    if !buf.is_empty() {
        return Err(manifest_error(
            start_line,
            "unterminated `[...]` array or `{...}` inline table",
        ));
    }
    Ok(out)
}

fn update_delimiters(line: &str, brackets: &mut i32, braces: &mut i32) {
    let mut in_str = false;
    let mut escaped = false;
    for ch in line.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && in_str {
            escaped = true;
            continue;
        }
        if ch == '"' {
            in_str = !in_str;
            continue;
        }
        if !in_str {
            match ch {
                '[' => *brackets += 1,
                ']' => *brackets -= 1,
                '{' => *braces += 1,
                '}' => *braces -= 1,
                _ => {}
            }
        }
    }
}

fn split_top_level_commas(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_str = false;
    let mut escaped = false;
    let mut depth = 0i32;
    for (idx, ch) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && in_str {
            escaped = true;
            continue;
        }
        if ch == '"' {
            in_str = !in_str;
            continue;
        }
        if !in_str {
            match ch {
                '[' | '{' => depth += 1,
                ']' | '}' => depth -= 1,
                ',' if depth == 0 => {
                    parts.push(&s[start..idx]);
                    start = idx + 1;
                }
                _ => {}
            }
        }
    }
    parts.push(&s[start..]);
    parts
}

/// Package names (and dependency aliases) are lowercase ASCII letters, digits, `-` and `_`,
/// 1 to 64 characters, starting with a letter or digit, not ending with `-` or `_`, and
/// without `--`. The registry's own names are the subset without `_` that start with a
/// letter; `_` is kept here because path and git packages already use it.
pub fn valid_package_name(name: &str) -> Result<(), &'static str> {
    let b = name.as_bytes();
    if b.is_empty() || b.len() > 64 {
        Err("must be 1 to 64 characters")
    } else if !b
        .iter()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_'))
    {
        Err("may contain only lowercase ASCII letters, digits, `-` and `_`")
    } else if !b[0].is_ascii_alphanumeric() {
        Err("must start with a lowercase ASCII letter or a digit")
    } else if b.ends_with(b"-") || b.ends_with(b"_") || name.contains("--") {
        Err("may not end with `-` or `_` or contain `--`")
    } else {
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
    pub workspace_root: PathBuf,
    pub files: Vec<(PathBuf, String, SourceFile)>,
    pub package_policy: PackagePolicy,
    pub packages: BTreeMap<String, ResolvedPackage>,
    pub lockfile: Option<Lockfile>,
}

/// Loads `trout.toml` (accepting either a path to `trout.toml` or a directory containing one)
/// and recursively resolves all local, workspace, path, and pinned git dependencies in
/// deterministic topological order.
pub fn resolve_project(manifest_or_dir: &Path) -> Result<ResolvedProject, ManifestError> {
    resolve_project_with_options(manifest_or_dir, &ResolveOptions::default())
}

/// The directory holding `manifest`. A bare file name such as `trout.toml` has the
/// empty path as its parent; that means the current directory.
pub fn manifest_dir(manifest: &Path) -> &Path {
    match manifest.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    }
}

/// Loads and resolves a Trout project or workspace member with explicit resolution options
/// (`offline`, `locked`, `cache_dir`, `include_dev_deps`, etc.).
pub fn resolve_project_with_options(
    manifest_or_dir: &Path,
    opts: &ResolveOptions,
) -> Result<ResolvedProject, ManifestError> {
    let manifest_path = if manifest_or_dir.is_dir() {
        manifest_or_dir.join("trout.toml")
    } else {
        manifest_or_dir.to_path_buf()
    };
    let root_dir = manifest_dir(&manifest_path).to_path_buf();
    let toml_src = std::fs::read_to_string(&manifest_path).map_err(|e| ManifestError {
        code: "E0148",
        message: format!("failed reading `{}`: {e}", manifest_path.display()),
    })?;
    let manifest = TroutManifest::parse_toml(&toml_src)?;
    crate::pkg::source::validate_no_build_scripts(&root_dir, &manifest.package_name)?;

    // If this manifest uses workspaces, dependencies, or belongs to an enclosing `[workspace]`,
    // use the full MVS + capability-gated package resolver.
    let enclosing_ws = crate::pkg::workspace::find_enclosing_workspace(&root_dir)?;
    if manifest.has_dependencies() || enclosing_ws.is_some() || opts.locked {
        return crate::pkg::workspace::resolve_project_via_workspace(&manifest_path, opts);
    }

    // Fast path for standalone single-package manifests (preserves exact v0.1 behavior)
    let entry_path = manifest.resolved_entry_path(&root_dir);
    let src_root = entry_path
        .parent()
        .unwrap_or(root_dir.as_path())
        .to_path_buf();

    let mut visited: BTreeSet<PathBuf> = BTreeSet::new();
    let mut visiting: Vec<PathBuf> = Vec::new();
    let mut ordered: Vec<(PathBuf, String, SourceFile)> = Vec::new();

    visit_local_module(
        &entry_path,
        &src_root,
        &root_dir,
        &BTreeSet::new(),
        &mut visited,
        &mut visiting,
        &mut ordered,
    )?;

    let package_policy = PackagePolicy::from_standalone_manifest(&manifest, &root_dir);

    Ok(ResolvedProject {
        manifest,
        workspace_root: root_dir.clone(),
        root_dir,
        files: crate::stdlib::link(ordered)?,
        package_policy,
        packages: BTreeMap::new(),
        lockfile: None,
    })
}

pub(crate) fn visit_local_module(
    path: &Path,
    src_root: &Path,
    root_dir: &Path,
    external_dep_aliases: &BTreeSet<String>,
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
            visit_local_module(
                &sibling_spec,
                src_root,
                root_dir,
                external_dep_aliases,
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
        // Toolchain imports and external package imports are resolved separately.
        if first == "std" || external_dep_aliases.contains(first) {
            continue;
        }
        let target = locate_import(&imp.path.display_str(), src_root, root_dir)?;
        visit_local_module(
            &target,
            src_root,
            root_dir,
            external_dep_aliases,
            visited,
            visiting,
            ordered,
        )?;
    }

    visiting.pop();
    visited.insert(canon.clone());
    ordered.push((canon, src, ast));
    Ok(())
}

pub(crate) fn locate_import(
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

pub(crate) fn strip_toml_comment(line: &str) -> &str {
    let mut in_str = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && in_str {
            escaped = true;
            continue;
        }
        if ch == '"' {
            in_str = !in_str;
        } else if ch == '#' && !in_str {
            return &line[..idx];
        }
    }
    line
}

pub(crate) fn parse_toml_string(val: &str, line: usize) -> Result<String, ManifestError> {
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
    for item in split_top_level_commas(inner) {
        let it = item.trim();
        if !it.is_empty() {
            out.push(parse_toml_string(it, line)?);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    fn ffi_manifest(target_body: &str) -> String {
        format!(
            "[package]\nname = \"p\"\nentry = \"src/main.tr\"\n[ffi.gpu]\nlib = \"gpu\"\nkind = \"static\"\n[ffi.gpu.aarch64-apple-darwin]\n{target_body}"
        )
    }

    #[test]
    fn ffi_target_tables_parse_and_validate() {
        let h = "a".repeat(64);
        let m = TroutManifest::parse_toml(&ffi_manifest(&format!(
            "archive = \"native/libgpu.a\"\nsha256 = \"{}\"\nframeworks = [\"Metal\", \"AppKit\"]\nlibs = [\"c++\"]\n",
            h.to_uppercase()
        )))
        .unwrap();
        let t = &m.ffi_libs["gpu"].targets["aarch64-apple-darwin"];
        assert_eq!(t.archive.as_deref(), Some("native/libgpu.a"));
        assert_eq!(t.sha256.as_deref(), Some(h.as_str()));
        assert_eq!(t.frameworks, ["Metal", "AppKit"]);
        assert_eq!(t.libs, ["c++"]);

        for bad in [
            "archive = \"../x.a\"\nsha256 = \"".to_string() + &h + "\"\n",
            "archive = \"/abs.a\"\nsha256 = \"".to_string() + &h + "\"\n",
            "archive = \"x.a\"\n".to_string(),
            "sha256 = \"".to_string() + &h + "\"\n",
            "frameworks = [\"-F/evil\"]\n".to_string(),
            "libs = [\"x y\"]\n".to_string(),
            "bogus = \"1\"\n".to_string(),
        ] {
            assert!(
                TroutManifest::parse_toml(&ffi_manifest(&bad)).is_err(),
                "should reject: {bad}"
            );
        }
        assert!(
            TroutManifest::parse_toml("[ffi.x.aarch64-apple-darwin]\nlibs = []\n").is_err(),
            "target table needs a base [ffi.x] table"
        );
    }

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
    fn quoted_keys_are_the_same_key_and_duplicates_are_refused() {
        let base = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n";
        let m = TroutManifest::parse_toml(&format!(
            "{base}[dependencies]\n\"dq\" = {{ path = \"../dq\" }}\n\n[dependencies.'sub']\npath = \"../sub\"\n\n\
             [capabilities]\n\"c\" = [\"Net\"]\n'd' = [\"FS\"]\n\n[trust]\n\"ffi\" = [\"c\"]\n'unverified' = [\"d\"]\n"
        ))
        .unwrap();
        assert!(m.dependencies.contains_key("dq") && m.dependencies.contains_key("sub"));
        assert_eq!(m.capabilities["c"], vec!["Net"]);
        assert_eq!(m.capabilities["d"], vec!["FS"]);
        assert_eq!(m.trust_ffi, vec!["c"]);
        assert_eq!(m.trust_unverified, vec!["d"]);

        for dup in [
            "[capabilities]\nc = [\"FS\"]\n\"c\" = [\"Net\"]\n",
            "[capabilities]\n'c' = [\"FS\"]\nc = [\"Net\"]\n",
            "[capabilities]\nc = [\"FS\"]\nc = [\"Net\"]\n",
            "[trust]\nffi = [\"a\"]\n\"ffi\" = [\"b\"]\n",
            "[dependencies]\n\"x\" = { path = \"../x\" }\nx = { path = \"../y\" }\n",
            "[dependencies]\nx = { path = \"../x\" }\n\n[dependencies.\"x\"]\npath = \"../y\"\n",
            "[capabilities]\nc = [\"FS\"]\n\n[capabilities]\nd = [\"Net\"]\n",
        ] {
            let err = TroutManifest::parse_toml(&format!("{base}{dup}")).unwrap_err();
            assert!(err.message.contains("duplicate"), "{dup}: {err}");
        }
    }

    #[test]
    fn whitespace_in_subtable_headers_names_the_same_table() {
        let base = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n";
        let ffi = "lib = \"z\"\nkind = \"dylib\"\n";
        for dup in [
            "[dependencies. foo]\npath = \"../a\"\n\n[dependencies.foo]\npath = \"../b\"\n"
                .to_string(),
            "[dependencies.foo ]\npath = \"../a\"\n\n[dependencies.foo]\npath = \"../b\"\n"
                .to_string(),
            "[dev-dependencies.  foo]\npath = \"../a\"\n\n[dev-dependencies.foo]\npath = \"../b\"\n"
                .to_string(),
            "[workspace.dependencies. foo]\npath = \"../a\"\n\n\
             [workspace.dependencies.foo]\npath = \"../b\"\n"
                .to_string(),
            "[dependencies. \"foo\"]\npath = \"../a\"\n\n[dependencies.foo]\npath = \"../b\"\n"
                .to_string(),
            format!("[ffi. z]\n{ffi}\n[ffi.z]\n{ffi}"),
            format!("[ffi.z ]\n{ffi}\n[ffi.z]\n{ffi}"),
            format!("[ffi. 'z']\n{ffi}\n[ffi.z]\n{ffi}"),
        ] {
            let err = TroutManifest::parse_toml(&format!("{base}{dup}")).unwrap_err();
            assert!(err.message.contains("duplicate"), "{dup}: {err}");
        }
        let m = TroutManifest::parse_toml(&format!(
            "{base}[dependencies. foo ]\npath = \"../a\"\n\n[ffi. z ]\n{ffi}"
        ))
        .unwrap();
        assert_eq!(m.dependencies["foo"].alias, "foo");
        assert!(m.ffi_libs.contains_key("z"));
    }

    #[test]
    fn parses_workspace_dependencies_capabilities_ffi_and_rejects_build_scripts_and_branches() {
        let toml = r#"
[workspace]
members = [
    "app",
    "core_math",
]

[workspace.dependencies]
shared = { git = "file:///tmp/shared", tag = "v1.2.0", version = "1.2.0", allow_effects = ["Net", "Clock"] }

[dependencies]
math = { path = "../core_math", version = "0.1.0" }

[dev-dependencies.mock_net]
path = "../mock_net"
allow_effects = ["Net"]

[capabilities]
transitive_dep = ["FS"]

[trust]
modules = ["src/ffi.tr"]
packages = ["sqlite_ffi"]
unverified = ["proto"]
ffi = ["sqlite_ffi"]

[ffi.sqlite]
lib = "sqlite3"
kind = "static"
header = "include/sqlite3.h"
"#;
        let m = TroutManifest::parse_toml(toml).expect("valid extended manifest");
        let ws = m.workspace.as_ref().unwrap();
        assert_eq!(ws.members, vec!["app", "core_math"]);
        assert_eq!(
            ws.dependencies["shared"].allow_effects,
            vec!["Clock", "Net"]
        );
        assert_eq!(
            m.dependencies["math"].source,
            DependencySource::Path("../core_math".into())
        );
        assert_eq!(m.dev_dependencies["mock_net"].allow_effects, vec!["Net"]);
        assert_eq!(m.capabilities["transitive_dep"], vec!["FS"]);
        assert_eq!(m.trust_packages, vec!["sqlite_ffi"]);
        assert_eq!(m.ffi_libs["sqlite"].lib, "sqlite3");
        assert_eq!(m.ffi_libs["sqlite"].kind, "static");

        // Reject arbitrary build scripts (E0163)
        for bad in [
            "[package]\nbuild = \"build.rs\"\n",
            "[build]\nscript = \"run.sh\"\n",
            "[scripts]\npostinstall = \"curl evil\"\n",
            "[dependencies]\nfoo = { path = \"../foo\", postinstall = \"evil\" }\n",
        ] {
            assert_eq!(
                TroutManifest::parse_toml(bad).unwrap_err().code,
                "E0163",
                "{bad}"
            );
        }

        // Reject floating git branches and unpinned git deps (E0160)
        for bad in [
            "[dependencies]\nfoo = { git = \"https://example.com/a\", branch = \"main\" }\n",
            "[dependencies]\nfoo = { git = \"https://example.com/a\" }\n",
        ] {
            assert_eq!(
                TroutManifest::parse_toml(bad).unwrap_err().code,
                "E0160",
                "{bad}"
            );
        }

        // Reject unknown effects, invalid FFI, bad dep combinations, subtable errors (E0149)
        for bad in [
            "[dependencies]\nfoo = { path = \"../foo\", allow_effects = [\"Teleport\"] }\n",
            "[ffi.bad]\nlib = \"-lcurl; rm -rf /\"\n",
            "[ffi.bad]\nlib = \"ok\"\nkind = \"weird\"\n",
            "[ffi.bad]\nlib = \"ok\"\nheader = \"../escape.h\"\n",
            "[ffi.bad]\nkind = \"static\"\n",
            "[ffi.bad]\nlib = \"ok\"\nextra = \"x\"\n",
            "[ffi.a.b]\nlib = \"ok\"\n",
            "[workspace]\nmembers = [\"../escape\"]\n",
            "[dependencies]\nfoo = { path = \"../a\", git = \"https://x\" }\n",
            "[dependencies]\nfoo = { git = \"https://x\", rev = \"a\", tag = \"v1.0.0\" }\n",
            "[dependencies]\nfoo = { path = \"../a\", rev = \"abc\" }\n",
            "[dependencies]\nfoo = {}\n",
            "[dependencies]\nfoo = 123\n",
            "[dependencies]\nfoo = { path = \"../a\", unknown = \"x\" }\n",
            "[dependencies]\nfoo = { path = \"../a\" }\nfoo = { path = \"../b\" }\n",
            "[dev-dependencies]\nfoo = { path = \"../a\" }\nfoo = { path = \"../b\" }\n",
            "[workspace.dependencies]\nfoo = { path = \"../a\" }\nfoo = { path = \"../b\" }\n",
            "[dependencies.a.b]\npath = \"../a\"\n",
            "[dependencies]\nfoo = { workspace = 123 }\n",
            "[workspace]\nmembers = [\n\"a\"\n",
            "[package]\nversion = \"not-semver\"\n",
        ] {
            assert_eq!(
                TroutManifest::parse_toml(bad).unwrap_err().code,
                "E0149",
                "{bad}"
            );
        }

        // Subtables for dependencies & workspace.dependencies, escaped strings, bare registry version
        let sub = r#"
[dependencies]
reg = "1.2.3"

[dependencies.sub_dep]
package = "real_pkg"
git = "https://example.com/repo"
rev = "abcdef"
version = "1.0.0"

[workspace.dependencies.ws_dep]
path = "a\"b\\c"
allow_effects = ["IO"]
"#;
        let ms = TroutManifest::parse_toml(sub).unwrap();
        assert_eq!(
            ms.dependencies["reg"].source,
            DependencySource::Registry {
                registry_id: PUBLIC_REGISTRY_ID.to_string()
            }
        );
        assert_eq!(ms.dependencies["sub_dep"].target_package_name(), "real_pkg");
        assert_eq!(
            ms.workspace.as_ref().unwrap().dependencies["ws_dep"].source,
            DependencySource::Path("a\"b\\c".into())
        );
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
