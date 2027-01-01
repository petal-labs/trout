//! Original source declarations, before package and std linkage rewrites.
//! Handles are local to one snapshot. Use `ModuleId::encode` or `DeclarationId::encode` for persistence.
mod collect;
mod encoding;

use std::collections::{BTreeMap, HashMap};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use trout_syntax::{SourceFile, Span};

use crate::ResolvedProject;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PackageId {
    pub name: String,
    pub version: String,
    /// Logical source from resolution: local, git URL with revision, registry, std or loose.
    pub source: String,
    /// Portable workspace-relative locator of a local package.
    pub locator: String,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ModuleId {
    pub package: Arc<PackageId>,
    pub segments: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Space {
    Type,
    Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Function,
    Ghost,
    Struct,
    Enum,
    Variant,
    Alias,
    Constant,
    Spec,
    Extern,
}

impl Kind {
    pub fn space(self) -> Space {
        match self {
            Self::Struct | Self::Enum | Self::Alias | Self::Spec => Space::Type,
            _ => Space::Value,
        }
    }
}

/// Framed path/type tokens distinguish associated declarations and trait implementations.
/// Nested enum variants extend their enclosing scope.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DeclarationName {
    pub module: Arc<ModuleId>,
    pub owner: Arc<[String]>,
    pub space: Space,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DeclarationId {
    pub name: DeclarationName,
    pub kind: Kind,
}

/// Selected source definition and the resolved declarations read by its body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundDefinition {
    pub id: DeclarationId,
    pub reads: Vec<DeclarationId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Handle(u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModuleHandle(u32);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Location {
    pub file: Arc<Path>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct Declaration {
    pub id: DeclarationId,
    pub module: ModuleHandle,
    pub signature: Option<Location>,
    pub definition: Option<Location>,
    pub is_test: bool,
    pub is_sim_test: bool,
    pub ambiguous: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conflict {
    pub name: String,
    pub first: Location,
    pub second: Location,
}

#[derive(Debug, Default)]
struct Names {
    types: HashMap<String, Handle>,
    values: HashMap<String, Handle>,
}

#[derive(Debug, Default)]
struct Module {
    files: Vec<Arc<Path>>,
    scopes: BTreeMap<Arc<[String]>, Names>,
}

#[derive(Debug, Default)]
pub struct DeclarationIndex {
    records: Vec<Declaration>,
    conflicts: Vec<Conflict>,
    module_handles: BTreeMap<Arc<ModuleId>, ModuleHandle>,
    modules: Vec<Module>,
}

impl DeclarationIndex {
    pub fn module_handle(&self, id: &ModuleId) -> Option<ModuleHandle> {
        self.module_handles.get(id).copied()
    }

    pub fn find_member(
        &self,
        module: ModuleHandle,
        owner: &[String],
        space: Space,
        name: &str,
    ) -> Option<Handle> {
        let scope = self.modules.get(module.0 as usize)?.scopes.get(owner)?;
        let handle = match space {
            Space::Type => &scope.types,
            Space::Value => &scope.values,
        }
        .get(name)?;
        (!self.records[handle.0 as usize].ambiguous).then_some(*handle)
    }

    pub fn find(&self, name: &DeclarationName) -> Option<Handle> {
        self.find_member(
            self.module_handle(&name.module)?,
            &name.owner,
            name.space,
            &name.name,
        )
    }

    pub fn get(&self, handle: Handle) -> Option<&Declaration> {
        self.records.get(handle.0 as usize)
    }

    pub fn declarations(&self) -> &[Declaration] {
        &self.records
    }

    pub fn conflicts(&self) -> &[Conflict] {
        &self.conflicts
    }

    pub fn modules(&self) -> impl Iterator<Item = (&ModuleId, &[Arc<Path>])> {
        self.module_handles
            .iter()
            .map(|(m, h)| (m.as_ref(), self.modules[h.0 as usize].files.as_slice()))
    }
}

#[derive(Clone, Debug)]
struct PackageRoot {
    package: Arc<PackageId>,
    entry: PathBuf,
    deps: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default)]
pub struct IndexContext {
    roots: BTreeMap<String, PackageRoot>,
    default: String,
}

fn local(name: String, version: String, locator: String) -> PackageId {
    PackageId {
        name,
        version,
        source: "local".into(),
        locator,
    }
}

pub(crate) fn disk_path(path: &Path) -> PathBuf {
    let path = path
        .to_str()
        .and_then(crate::paths::path_from_uri)
        .unwrap_or_else(|| path.to_owned());
    if let Ok(existing) = path.canonicalize() {
        return existing;
    }
    // Editor buffers and local git locators can name files that do not exist
    // yet. Resolve their existing parent directories just as for a saved file.
    let absolute = std::path::absolute(&path).unwrap_or(path);
    for parent in absolute.ancestors().skip(1) {
        if let Ok(existing) = parent.canonicalize() {
            return existing.join(absolute.strip_prefix(parent).expect("ancestor of path"));
        }
    }
    absolute
}

pub(crate) fn implementation_path(path: &Path) -> PathBuf {
    match path
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(|s| s.strip_suffix(".spec.tr"))
    {
        Some(stem) => path.with_file_name(format!("{stem}.tr")),
        None => path.to_owned(),
    }
}

/// Module owner of a canonical source path relative to its package entry.
pub(crate) fn module_segments(path: &Path, entry: &Path) -> Result<Vec<String>, String> {
    let file = implementation_path(path);
    let entry = implementation_path(entry);
    let mut segments = Vec::new();
    if file != entry {
        let relative = file
            .strip_prefix(entry.parent().unwrap_or(Path::new("")))
            .map_err(|_| {
                format!(
                    "{} outside module root for {}",
                    path.display(),
                    entry.display()
                )
            })?;
        let stem = relative.with_extension("");
        for c in stem.components() {
            let Component::Normal(s) = c else {
                return Err(format!("invalid module path {}", path.display()));
            };
            segments.push(
                s.to_str()
                    .ok_or_else(|| format!("non-UTF-8 module path {}", path.display()))?
                    .to_owned(),
            );
        }
        if segments.last().is_some_and(|s| s == "mod") {
            segments.pop();
        }
    }
    Ok(segments)
}

impl IndexContext {
    pub fn loose(entry: &Path) -> Self {
        let package = PackageId {
            name: String::new(),
            version: String::new(),
            source: "loose".into(),
            locator: String::new(),
        };
        let root = PackageRoot {
            package: Arc::new(package),
            entry: implementation_path(&disk_path(entry)),
            deps: BTreeMap::new(),
        };
        Self {
            roots: BTreeMap::from([(String::new(), root)]),
            default: String::new(),
        }
    }

    pub fn project(project: &ResolvedProject) -> Result<Self, String> {
        let mut roots = BTreeMap::new();
        let default = project.manifest.package_name.clone();
        for (name, pkg) in &project.packages {
            let package = match pkg.source_label.as_str() {
                "workspace" | "path" => local(
                    name.clone(),
                    pkg.version.to_string(),
                    pkg.rel_path.clone().unwrap_or_default(),
                ),
                source if source.starts_with("git+") => {
                    let (url, rev) = source[4..].rsplit_once('#').ok_or("missing git revision")?;
                    let path = crate::paths::path_from_uri(url)
                        .or_else(|| Path::new(url).is_absolute().then(|| PathBuf::from(url)));
                    let (source, locator) = if let Some(path) = path {
                        let relative = crate::pkg::workspace::relative_display(
                            &disk_path(&project.workspace_root),
                            &disk_path(&path),
                        )
                        .map_err(|e| e.to_string())?;
                        (format!("git-file#{rev}"), relative)
                    } else {
                        (source.to_owned(), String::new())
                    };
                    PackageId {
                        name: name.clone(),
                        version: pkg.version.to_string(),
                        source,
                        locator,
                    }
                }
                source => PackageId {
                    name: name.clone(),
                    version: pkg.version.to_string(),
                    source: source.into(),
                    locator: String::new(),
                },
            };
            roots.insert(
                name.clone(),
                PackageRoot {
                    package: Arc::new(package),
                    entry: disk_path(&pkg.manifest.resolved_entry_path(&pkg.root_dir)),
                    deps: pkg.dep_aliases.clone(),
                },
            );
        }
        roots.entry(default.clone()).or_insert_with(|| PackageRoot {
            package: Arc::new(local(
                default.clone(),
                project.manifest.version.clone(),
                ".".into(),
            )),
            entry: disk_path(&project.manifest.resolved_entry_path(&project.root_dir)),
            deps: BTreeMap::new(),
        });
        Ok(Self { roots, default })
    }

    /// Expand a resolved package slot into its canonical module identity in this snapshot.
    pub fn import_module(&self, resolved: &str) -> Option<ModuleId> {
        let mut parts = resolved.split("::");
        let package = match parts.next()? {
            "std" => toolchain_package(),
            "<loose>" => &self.roots.get("")?.package,
            slot => &self.roots.get(slot)?.package,
        };
        Some(ModuleId {
            package: package.clone(),
            segments: parts.map(str::to_owned).collect(),
        })
    }

    /// Build from the original source text. The linked AST supplies only its owning package
    /// or std module; linked identifiers and injected imports never enter a persistent key.
    pub fn index<'a>(
        &self,
        units: impl IntoIterator<Item = (&'a Path, &'a str, &'a SourceFile)>,
    ) -> Result<DeclarationIndex, String> {
        self.index_with_resolutions(units, None)
    }

    pub fn index_with_resolutions<'a>(
        &self,
        units: impl IntoIterator<Item = (&'a Path, &'a str, &'a SourceFile)>,
        bindings: Option<&crate::imports::ResolutionMap>,
    ) -> Result<DeclarationIndex, String> {
        let mut index = DeclarationIndex::default();
        for (path, src, linked) in units {
            let original = trout_syntax::documents::parse_document(path, src)
                .map_err(|e| format!("{}: {}", path.display(), e.message))?;
            self.add_file(
                &mut index,
                path,
                linked,
                &original,
                bindings.and_then(|b| b.imports().get(path)),
            )?;
        }
        Ok(index)
    }

    /// Index parsed source before linkage, e.g. during package binding.
    pub fn index_parsed<'a>(
        &self,
        units: impl IntoIterator<Item = (&'a Path, &'a SourceFile)>,
    ) -> Result<DeclarationIndex, String> {
        let mut index = DeclarationIndex::default();
        for (path, ast) in units {
            self.add_file(&mut index, path, ast, ast, None)?;
        }
        Ok(index)
    }

    fn add_file(
        &self,
        index: &mut DeclarationIndex,
        path: &Path,
        linked: &SourceFile,
        original: &SourceFile,
        bindings: Option<&crate::imports::FileImports>,
    ) -> Result<(), String> {
        let std = toolchain_package();
        let root = self
            .roots
            .get(linked.package_id.as_ref().unwrap_or(&self.default))
            .ok_or_else(|| format!("missing package context for {}", path.display()))?;
        let module = if let Some(name) = &linked.std_module {
            ModuleId {
                package: std.clone(),
                segments: name
                    .trim_start_matches("std::")
                    .split("::")
                    .map(str::to_owned)
                    .collect(),
            }
        } else {
            let segments = module_segments(&disk_path(path), &root.entry)?;
            ModuleId {
                package: root.package.clone(),
                segments,
            }
        };
        collect::file(
            index,
            Arc::new(module),
            path,
            original,
            root,
            self,
            bindings,
        );
        Ok(())
    }
}

fn toolchain_package() -> &'static Arc<PackageId> {
    static STD: std::sync::OnceLock<Arc<PackageId>> = std::sync::OnceLock::new();
    STD.get_or_init(|| {
        Arc::new(PackageId {
            name: "std".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            source: "toolchain".into(),
            locator: String::new(),
        })
    })
}
