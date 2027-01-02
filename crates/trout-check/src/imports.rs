//! Resolve imports once on original source identifiers, then rewrite each selected
//! reference for the checker, verifier and lowering using the same bindings.
mod exports;
mod rewrite;
pub use exports::PublicExport;
mod surface;
use crate::identity::{DeclarationId, DeclarationName, IndexContext, Kind, Space};
use crate::{
    manifest::ManifestError,
    pkg::bind::BoundUnit,
    stdlib::{error, fmt_member},
};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};
use trout_syntax::Span;
use trout_syntax::ast::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportTarget {
    /// Resolved package and file-module segments, independent of the importing alias.
    pub module: String,
    pub definition: Arc<Path>,
    pub declaration: Option<Arc<DeclarationTarget>>,
    pub use_span: Span,
}
impl ImportTarget {
    fn annotate(&self, import: &mut Import) {
        import.resolved = Some(Box::new(ResolvedImport {
            module: self.module.clone(),
            member: self.declaration.as_ref().map(|d| d.name.clone()),
        }));
    }

    pub fn declaration_id(&self, context: &IndexContext) -> Option<DeclarationId> {
        self.declaration.as_ref()?.declaration_id(context)
    }
}

fn import_target<'a>(scope: &'a FileImports, import: &Import) -> Option<&'a ImportTarget> {
    let alias = import.alias.as_deref().unwrap_or(import.path.last_ident());
    scope.get(alias)?.iter().find(|t| t.use_span == import.span)
}

/// Bindings by source file and alias. A spelling can bind distinct type and value items.
pub type FileImports = BTreeMap<String, Vec<ImportTarget>>;
pub type ImportMap = BTreeMap<PathBuf, FileImports>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeclarationTarget {
    pub module: Arc<str>,
    pub name: String,
    visibility: Visibility,
    pub file: Arc<Path>,
    pub span: Span,
    pub kind: Kind,
    pub enum_owner: Option<String>,
}
impl DeclarationTarget {
    pub fn declaration_id(&self, context: &IndexContext) -> Option<DeclarationId> {
        Some(DeclarationId {
            kind: self.kind,
            name: DeclarationName {
                module: context.import_module(&self.module)?.into(),
                name: self.name.clone(),
                space: self.kind.space(),
                owner: self
                    .enum_owner
                    .as_ref()
                    .map(|n| vec!["@enum".into(), n.clone()])
                    .unwrap_or_default()
                    .into(),
            },
        })
    }
}
/// A source path selects this declaration before any remaining associated members.
#[derive(Clone, Debug)]
pub struct Reference {
    pub declaration: Arc<DeclarationTarget>,
    pub remaining_segments: usize,
    member: Option<Arc<SpecItem>>,
}

impl Reference {
    /// The associated member selected after the owning type or spec, when available.
    pub fn member_location(&self) -> Option<(&Path, Span)> {
        self.member.as_ref().map(|m| (m.file.as_ref(), m.span))
    }
}

#[derive(Clone, Debug, Default)]
pub struct ResolutionMap {
    imports: ImportMap,
    exports: BTreeMap<String, PublicExport>,
    /// File ownership and direct dependency slots used to bind this snapshot.
    modules: BTreeMap<PathBuf, String>,
    dependencies: BTreeMap<String, Arc<BTreeMap<String, String>>>,
    references: BTreeMap<PathBuf, BTreeMap<(usize, usize), Reference>>,
}
impl ResolutionMap {
    /// Explicit public paths in deterministic order, with their defining targets.
    pub fn exports(&self) -> &BTreeMap<String, PublicExport> {
        &self.exports
    }
    pub fn imports(&self) -> &ImportMap {
        &self.imports
    }
    pub fn module(&self, file: &Path) -> Option<&str> {
        self.modules.get(file).map(String::as_str)
    }
    pub fn dependency_aliases(&self) -> impl Iterator<Item = (&str, &str, &str)> {
        self.dependencies.iter().flat_map(|(package, deps)| {
            deps.iter()
                .map(move |(alias, slot)| (package.as_str(), alias.as_str(), slot.as_str()))
        })
    }
    pub fn reference(&self, file: &Path, span: Span) -> Option<&Reference> {
        self.references.get(file)?.get(&(span.start, span.end))
    }
    /// Resolved source path covering an editor cursor, using the ordered span index.
    pub fn reference_at(&self, file: &Path, offset: usize) -> Option<(Span, &Reference)> {
        let (&(start, end), reference) = self
            .references
            .get(file)?
            .range(..=(offset, usize::MAX))
            .next_back()?;
        (offset < end).then_some((Span { start, end }, reference))
    }
    /// Bindings within an original declaration, in source order. Offsets find
    /// the uses, but are not themselves part of persistent declaration keys.
    pub fn references_in(&self, file: &Path, span: Span) -> impl Iterator<Item = &Reference> {
        self.references.get(file).into_iter().flat_map(move |refs| {
            refs.range((span.start, 0)..=(span.end, usize::MAX))
                .filter(move |((_, end), _)| *end <= span.end)
                .map(|(_, reference)| reference)
        })
    }
    pub fn references(&self, file: &Path) -> impl Iterator<Item = (Span, &Reference)> {
        self.references
            .get(file)
            .into_iter()
            .flatten()
            .map(|(&(start, end), r)| (Span { start, end }, r))
    }
}
#[derive(Debug)]
struct SpecItem {
    space: Space,
    name: String,
    visibility: Visibility,
    file: Arc<Path>,
    span: Span,
}

struct Module {
    file: std::sync::Arc<Path>,
    dependency: bool,
    names: BTreeMap<String, Vec<Arc<DeclarationTarget>>>,
    spec_prefixes: BTreeSet<String>,
    spec_items: BTreeMap<String, BTreeMap<String, Arc<SpecItem>>>,
    spec_constants: BTreeMap<String, BTreeSet<String>>,
    variants: BTreeSet<(String, String)>,
    /// Spec-owned records and enums, indexed by leaf within their declaring spec.
    nested_types: BTreeMap<String, BTreeSet<String>>,
}
#[derive(Default)]
struct Symbols {
    exports: BTreeMap<String, PublicExport>,
    modules: BTreeMap<String, Module>,
    project_values: BTreeSet<String>,
    project_types: BTreeSet<String>,
    fractional_clock_types: BTreeSet<String>,
    struct_aliases: BTreeMap<String, String>,
    /// Types and functions whose linked name is the name in the source. Later phases find them
    /// by that name from any module.
    bare_types: BTreeSet<String>,
    bare_functions: BTreeSet<String>,
}

/// Ends the linked name of a type parameter or callback that would otherwise have the name of
/// a type or function. It can't appear in source, and messages leave it out.
const SHADOW: char = '\u{e000}';

/// A message or name as the user wrote it.
pub fn without_shadow_marks(text: &str) -> String {
    text.replace(SHADOW, "")
}

fn item_name(i: &TopItemKind) -> Option<&str> {
    match i {
        TopItemKind::Fn(d) | TopItemKind::GhostFn(d) => Some(&d.sig.name),
        TopItemKind::Struct(d) => Some(&d.name),
        TopItemKind::Enum(d) => Some(&d.name),
        TopItemKind::Const(d) => Some(&d.name),
        TopItemKind::TypeAlias(d) => Some(&d.name),
        TopItemKind::Spec(d) if d.path.segments.len() == 1 => Some(d.path.last_ident()),
        _ => None,
    }
}

pub(crate) fn declaration_span(file: &SourceFile, name: &str) -> Option<Span> {
    file.items.iter().find_map(|item| match &item.kind {
        _ if item_name(&item.kind) == Some(name) => Some(item.span),
        TopItemKind::Enum(e) => e.variants.iter().find(|v| v.name == name).map(|v| v.span),
        TopItemKind::ExternBlock(b) => b.fns.iter().find(|f| f.name == name).map(|f| f.span),
        _ => None,
    })
}

/// Names that have an intrinsic meaning when no type declaration is in scope.
pub(crate) fn builtin_type(name: &str) -> bool {
    crate::layout::primitive_layout(name).is_some()
        || matches!(
            name,
            "Box"
                | "Option"
                | "Result"
                | "PoolFull"
                | "Utf8Error"
                | "SharedPool"
                | "SharedChunk"
                | "isize"
                | "int"
                | "real"
                | "TaskGroup"
                | "TaskGraph"
                | "FutureFrame"
                | "ReserveErr"
        )
}

fn reserved(name: &str) -> bool {
    name.starts_with("std__") || name.starts_with("pkg__")
}
fn nested_type(module: &str, spec: &str, leaf: &str) -> String {
    crate::pkg::qualified_pkg_symbol(module, &format!("{spec}::{leaf}"))
}

fn package(module: &str) -> &str {
    module.split("::").next().unwrap_or(module)
}

impl Symbols {
    fn collect(units: &[BoundUnit]) -> Result<Self, ManifestError> {
        let mut result = Self::default();
        for u in units {
            let module_name: Arc<str> = u.module_key.as_str().into();
            let file: std::sync::Arc<Path> = u.path.as_path().into();
            let module = result
                .modules
                .entry(u.module_key.clone())
                .or_insert_with(|| Module {
                    file: file.clone(),
                    dependency: u.is_dependency,
                    names: BTreeMap::new(),
                    spec_prefixes: BTreeSet::new(),
                    spec_items: BTreeMap::new(),
                    spec_constants: BTreeMap::new(),
                    variants: BTreeSet::new(),
                    nested_types: BTreeMap::new(),
                });
            if crate::identity::implementation_path(&module.file)
                != crate::identity::implementation_path(&file)
            {
                return Err(error(format!(
                    "competing files for module {}: {} and {}",
                    u.module_key,
                    module.file.display(),
                    file.display()
                )));
            }
            if !u.path.to_string_lossy().ends_with(".spec.tr") {
                module.file = file.clone();
            }
            for i in &u.ast.items {
                let mut decls = Vec::new();
                let spec_name;
                let kind = match &i.kind {
                    TopItemKind::Fn(_) => Some(Kind::Function),
                    TopItemKind::GhostFn(_) => Some(Kind::Ghost),
                    TopItemKind::Struct(_) => Some(Kind::Struct),
                    TopItemKind::Enum(_) => Some(Kind::Enum),
                    TopItemKind::TypeAlias(_) => Some(Kind::Alias),
                    TopItemKind::Const(_) => Some(Kind::Constant),
                    TopItemKind::Spec(_) => Some(Kind::Spec),
                    _ => None,
                };
                if let Some(kind) = kind {
                    decls.push((
                        if let TopItemKind::Spec(spec) = &i.kind {
                            spec_name = spec.path.display_str().replace('.', "::");
                            for member in &spec.members {
                                if let Some(name) = member.name() {
                                    module
                                        .spec_items
                                        .entry(spec_name.clone())
                                        .or_default()
                                        .insert(
                                            name.into(),
                                            Arc::new(SpecItem {
                                                space: match member.kind {
                                                    SpecMemberKind::Struct(_)
                                                    | SpecMemberKind::Enum(_)
                                                    | SpecMemberKind::TypeAlias(_) => Space::Type,
                                                    _ => Space::Value,
                                                },
                                                name: format!("{spec_name}::{name}"),
                                                visibility: member.visibility.min(i.visibility),
                                                file: file.clone(),
                                                span: member.span,
                                            }),
                                        );
                                }
                                if let SpecMemberKind::Const(c) = &member.kind {
                                    module
                                        .spec_constants
                                        .entry(spec_name.clone())
                                        .or_default()
                                        .insert(c.name.clone());
                                }
                                let leaf = match &member.kind {
                                    SpecMemberKind::Struct(s) => &s.name,
                                    SpecMemberKind::Enum(e) => &e.name,
                                    _ => continue,
                                };
                                module
                                    .nested_types
                                    .entry(leaf.clone())
                                    .or_default()
                                    .insert(spec_name.clone());
                            }
                            if spec.path.segments.len() > 1 {
                                module
                                    .spec_prefixes
                                    .insert(spec.path.segments[0].name.clone());
                            }
                            &spec_name
                        } else {
                            item_name(&i.kind).expect("named declaration")
                        },
                        i.span,
                        kind,
                        None,
                    ));
                }
                if let TopItemKind::ExternBlock(block) = &i.kind {
                    decls.extend(
                        block
                            .fns
                            .iter()
                            .map(|f| (f.name.as_str(), f.span, Kind::Extern, None)),
                    );
                }
                if let TopItemKind::Enum(e) = &i.kind {
                    for v in &e.variants {
                        module.variants.insert((e.name.clone(), v.name.clone()));
                        decls.push((&v.name, v.span, Kind::Variant, Some(e.name.clone())));
                    }
                }
                for (name, span, kind, enum_owner) in decls {
                    let root_abi = kind == Kind::Extern
                        && !u.is_dependency
                        && u.dep_aliases.is_empty()
                        && name.starts_with("pkg__");
                    if (reserved(name) && !root_abi) || name == "std" {
                        return Err(error(format!(
                            "reserved declaration {name} at {}:{}",
                            file.display(),
                            span.start
                        )));
                    }
                    let declarations = module.names.entry(name.to_owned()).or_default();
                    if let Some(first) = declarations
                        .iter()
                        .find(|d| d.kind.space() == kind.space() && d.enum_owner == enum_owner)
                        && (u.is_dependency
                            || u.ast.std_module.is_some()
                            || !matches!(kind, Kind::Function | Kind::Ghost | Kind::Extern))
                    {
                        return Err(error(format!(
                            "duplicate declaration {name} in {} at {}:{} and {}:{}",
                            u.module_key,
                            first.file.display(),
                            first.span.start,
                            file.display(),
                            span.start
                        )));
                    }
                    declarations.push(Arc::new(DeclarationTarget {
                        module: module_name.clone(),
                        name: name.to_owned(),
                        visibility: match &i.kind {
                            TopItemKind::ExternBlock(block) => block
                                .visibility
                                .get(&span.start)
                                .copied()
                                .unwrap_or(i.visibility),
                            _ => i.visibility,
                        },
                        file: file.clone(),
                        span,
                        kind,
                        enum_owner,
                    }));
                }
                if u.module_key == "std::clock"
                    && let TopItemKind::Struct(d) = &i.kind
                    && matches!(d.name.as_str(), "Duration" | "Instant")
                    && d.fields.iter().any(|f| f.name == "submillis")
                {
                    result
                        .fractional_clock_types
                        .insert(qualified(&u.module_key, &d.name));
                }
            }
        }
        for (owner, module) in &result.modules {
            if package(owner) != "std" {
                result.project_types.extend(
                    module
                        .names
                        .iter()
                        .filter(|(_, ds)| ds.iter().any(|d| d.kind.space() == Space::Type))
                        .map(|(n, _)| n.clone()),
                );
                result.project_values.extend(
                    module
                        .names
                        .iter()
                        .filter(|(_, ds)| {
                            ds.iter().any(|d| {
                                matches!(
                                    d.kind,
                                    Kind::Function | Kind::Constant | Kind::Ghost | Kind::Extern
                                ) || (d.kind == Kind::Variant
                                    && builtin_variant_owner(&d.name).is_none()
                                    && d.name != "PoolFull")
                            })
                        })
                        .map(|(name, _)| name.clone()),
                );
            }
        }
        Ok(result)
    }

    fn find_bare_names(&mut self) {
        let mut types = BTreeSet::new();
        let mut functions = BTreeSet::new();
        for (key, module) in &self.modules {
            for (name, declarations) in &module.names {
                for d in declarations {
                    let space = d.kind.space();
                    let names = match (space, d.kind) {
                        (Space::Type, _) => &mut types,
                        (_, Kind::Function | Kind::Extern) => &mut functions,
                        _ => continue,
                    };
                    if self.linked(key, name, space) == *name {
                        names.insert(name.clone());
                    }
                }
            }
        }
        self.bare_types = types;
        self.bare_functions = functions;
    }

    fn linked(&self, module: &str, name: &str, space: Space) -> String {
        let m = &self.modules[module];
        let declarations = m.names.get(name);
        if package(module) == "std" {
            qualified(module, name)
        } else if m.dependency
            || (space == Space::Type && (module.contains("::") || builtin_type(name)))
            || declarations.is_some_and(|ds| {
                ds.iter().any(|d| {
                    d.kind.space() == space
                        && (d.kind == Kind::Ghost
                            || (module.contains("::")
                                && matches!(
                                    d.kind,
                                    Kind::Function | Kind::Constant | Kind::Extern
                                )))
                })
            })
        {
            crate::pkg::qualified_pkg_symbol(module, name)
        } else {
            name.to_owned()
        }
    }

    fn visible(
        &self,
        from: &str,
        module: &str,
        name: &str,
        space: Option<Space>,
    ) -> Result<&Arc<DeclarationTarget>, ManifestError> {
        let m = self
            .modules
            .get(module)
            .ok_or_else(|| error(format!("unknown module {module}")))?;
        let mut candidates = m
            .names
            .get(name)
            .into_iter()
            .flatten()
            .filter(|d| space.is_none_or(|s| s == d.kind.space()));
        let first = candidates.next();
        if let (Some(first), Some(other)) = (first, candidates.next()) {
            return Err(error(format!(
                "ambiguous item {module}::{name}: declarations at {}:{} and {}:{}",
                first.file.display(),
                first.span.start,
                other.file.display(),
                other.span.start
            )));
        }
        let kind = if package(module) == "std" {
            "standard"
        } else {
            "package"
        };
        let declaration = first
            .ok_or_else(|| error(format!("unknown or private {kind} symbol {module}::{name}")))?;
        if !declaration.visibility.accessible_from(module, from) {
            return Err(error(format!(
                "unknown or private {kind} symbol {module}::{name} from {from}; defined at {}:{}..{}",
                declaration.file.display(),
                declaration.span.start,
                declaration.span.end
            )));
        }
        Ok(declaration)
    }

    fn absolute_import(
        &self,
        unit: &BoundUnit,
        path: &trout_syntax::ast::Path,
        span: Span,
    ) -> Result<String, ManifestError> {
        let pkg = package(&unit.module_key);
        let head = &path.segments[0].name;
        let path = path.owner_key();
        let root = if head == "std" {
            "std"
        } else if let Some(target) = unit.dep_aliases.get(head) {
            let local = format!("{pkg}::{head}");
            if self.modules.contains_key(&local)
                || self
                    .modules
                    .get(pkg)
                    .is_some_and(|m| m.names.contains_key(head))
            {
                return Err(error(format!(
                    "ambiguous local and dependency name {head} at {}",
                    format_args!("{}:{}..{}", unit.path.display(), span.start, span.end)
                )));
            }
            target
        } else {
            pkg
        };
        Ok(if head == "std" {
            path.into_owned()
        } else if unit.dep_aliases.contains_key(head) {
            format!("{root}{}", &path[head.len()..])
        } else {
            format!("{root}::{path}")
        })
    }
    fn lookup(&self, from: &str, full: &str, span: Span) -> Result<ImportTarget, ManifestError> {
        let module = self.modules.get(full);
        let member = full.rsplit_once("::").filter(|(owner, n)| {
            self.modules
                .get(*owner)
                .is_some_and(|m| m.names.contains_key(*n))
        });
        let (owner, definition, declaration) = match (module, member) {
            (Some(m), None) => (full, m.file.clone(), None),
            (None, Some((owner, n))) => {
                let d = self.visible(from, owner, n, None)?;
                (owner, d.file.clone(), Some(d))
            }
            (Some(m), Some((owner, n))) => {
                return Err(error(format!(
                    "ambiguous import {full}: module {} and declaration {}:{}",
                    m.file.display(),
                    self.modules[owner].names[n][0].file.display(),
                    self.modules[owner].names[n][0].span.start
                )));
            }
            (None, None) => {
                return Err(error(format!("unresolved module or item import {full}")));
            }
        };
        Ok(ImportTarget {
            module: owner.to_owned(),
            definition,
            declaration: declaration.cloned(),
            use_span: span,
        })
    }
    /// Parsing expands a group into contiguous explicit bindings. Keep its absolute
    /// prefix (and, after export collection, its final module) for the next member.
    fn group_path(
        &self,
        unit: &BoundUnit,
        i: &Import,
        group: &ImportGroup,
        cached: &mut Option<(Span, String)>,
        resolve_exports: bool,
    ) -> Result<String, ManifestError> {
        if cached.as_ref().is_none_or(|(span, _)| *span != group.span) {
            let mut prefix = self.absolute_import(unit, &group.prefix, group.prefix.span)?;
            if resolve_exports && !self.exports.is_empty() {
                prefix = self
                    .expand_exports(&prefix, |_| false)
                    .expect("complete export index")
                    .into_owned();
            }
            *cached = Some((group.span, prefix));
        }
        let (_, prefix) = cached.as_ref().expect("initialized group prefix");
        Ok(format!("{prefix}::{}", i.path.last_ident()))
    }

    fn import_target(
        &self,
        unit: &BoundUnit,
        i: &Import,
        cached: &mut Option<(Span, String)>,
    ) -> Result<ImportTarget, ManifestError> {
        if i.reexport {
            let alias = i.alias.as_deref().unwrap_or(i.path.last_ident());
            return Ok(self.exports[&format!("{}::{alias}", unit.module_key)]
                .target
                .clone());
        }
        if let Some(group) = &i.group {
            let full = self.group_path(unit, i, group, cached, true)?;
            if let Some(export) = self.exports.get(&full) {
                return Ok(ImportTarget {
                    use_span: i.span,
                    ..export.target.clone()
                });
            }
            return self.lookup(&unit.module_key, &full, i.span);
        }
        let full = self.absolute_import(unit, &i.path, i.span)?;
        if self.exports.is_empty() {
            return self.lookup(&unit.module_key, &full, i.span);
        }
        let canonical = self
            .expand_exports(&full, |_| false)
            .expect("complete export index");
        self.lookup(&unit.module_key, &canonical, i.span)
    }

    fn imports<'a>(
        &self,
        unit: &BoundUnit,
        imports: impl Iterator<Item = &'a Import>,
        file_scope: bool,
    ) -> Result<FileImports, ManifestError> {
        let mut bindings: FileImports = BTreeMap::new();
        let mut group_prefix = None;
        for i in imports {
            if i.span.end == 0 {
                continue;
            }
            let alias = i.alias.as_deref().unwrap_or(i.path.last_ident());
            let at = || format!("{}:{}..{}", unit.path.display(), i.span.start, i.span.end);
            if alias == "std" || reserved(alias) {
                return Err(error(format!("reserved import alias {alias} at {}", at())));
            }
            let target = self
                .import_target(unit, i, &mut group_prefix)
                .map_err(|e| error(format!("{} at {}", e.message, at())))?;
            let declaration = target.declaration.as_ref();
            let kind = declaration.map(|d| d.kind);
            let overlaps = |other: Option<Kind>| {
                kind.is_none() || other.is_none() || kind.map(Kind::space) == other.map(Kind::space)
            };
            let aliases = bindings.entry(alias.to_owned()).or_default();
            if let Some(other) = aliases
                .iter()
                .find(|d| overlaps(d.declaration.as_ref().map(|t| t.kind)))
            {
                return Err(error(format!(
                    "duplicate import alias {alias} at {} and {}",
                    other.use_span.start,
                    at()
                )));
            }
            if file_scope
                && !i.reexport
                && !self.exports.is_empty()
                && let Some(export) = self.exports.get(&format!("{}::{alias}", unit.module_key))
                && overlaps(export.target.declaration.as_ref().map(|d| d.kind))
            {
                return Err(error(format!(
                    "import alias {alias} at {} conflicts with public export at {}:{}..{}",
                    at(),
                    export.file.display(),
                    export.target.use_span.start,
                    export.target.use_span.end
                )));
            }
            if file_scope
                && let Some(d) = self.modules[&unit.module_key]
                    .names
                    .get(alias)
                    .and_then(|ds| ds.iter().find(|d| overlaps(Some(d.kind))))
            {
                return Err(error(format!(
                    "import alias {alias} at {} conflicts with {}:{}",
                    at(),
                    d.file.display(),
                    d.span.start
                )));
            }
            aliases.push(target);
        }
        Ok(bindings)
    }
}

/// Detect cycles in the selected graph, including explicit loose inputs and toolchain files.
fn check_cycles(
    units: &[BoundUnit],
    scopes: &[FileImports],
    item_scopes: &[BTreeMap<usize, FileImports>],
) -> Result<(), ManifestError> {
    let mut edges = BTreeMap::<&str, Vec<(&str, &Path, Span)>>::new();
    for ((u, scope), specs) in units.iter().zip(scopes).zip(item_scopes) {
        for target in std::iter::once(scope)
            .chain(specs.values())
            .flat_map(|s| s.values().flatten())
        {
            if target.module == u.module_key && target.declaration.is_some() {
                continue;
            }
            edges.entry(&u.module_key).or_default().push((
                &target.module,
                &u.path,
                target.use_span,
            ));
        }
    }
    let mut done = BTreeSet::new();
    for root in edges.keys().copied() {
        let mut active = Vec::new();
        let mut stack = vec![(root, 0)];
        let mut visiting = BTreeSet::new();
        while let Some((node, next)) = stack.last_mut() {
            if done.contains(node) {
                stack.pop();
                continue;
            }
            visiting.insert(*node);
            if let Some(&(target, file, span)) = edges.get(node).and_then(|v| v.get(*next)) {
                *next += 1;
                if done.contains(target) {
                    continue;
                }
                if visiting.contains(target) {
                    let mut cycle: Vec<_> = active
                        .iter()
                        .skip_while(|(owner, _, _)| *owner != target)
                        .map(|(owner, path, offset): &(&str, &Path, usize)| {
                            format!("{owner} at {}:{offset}", path.display())
                        })
                        .collect();
                    cycle.push(format!("{node} at {}:{}", file.display(), span.start));
                    cycle.push(target.to_owned());
                    return Err(ManifestError {
                        code: "E0151",
                        message: format!("cyclic module import: {}", cycle.join(" -> ")),
                    });
                }
                active.push((*node, file, span.start));
                stack.push((target, 0));
            } else {
                done.insert(*node);
                visiting.remove(node);
                stack.pop();
                active.pop();
            }
        }
    }
    Ok(())
}

pub(crate) fn workspace(units: &mut [BoundUnit]) -> Result<ResolutionMap, ManifestError> {
    let mut symbols = Symbols::collect(units)?;
    symbols.collect_exports(units)?;
    let scopes = units
        .iter()
        .map(|u| symbols.imports(u, u.ast.imports.iter(), true))
        .collect::<Result<Vec<_>, _>>()?;
    let item_scopes = units
        .iter()
        .map(|u| {
            let mut scopes = BTreeMap::new();
            for item in &u.ast.items {
                let mut imports = item.kind.scoped_imports().peekable();
                if imports.peek().is_some() {
                    scopes.insert(item.span.start, symbols.imports(u, imports, false)?);
                }
            }
            Ok(scopes)
        })
        .collect::<Result<Vec<_>, ManifestError>>()?;
    check_cycles(units, &scopes, &item_scopes)?;
    symbols.struct_aliases = struct_aliases(units, &scopes, &symbols)?;
    symbols.find_bare_names();
    let has_specs = units.iter().any(|u| {
        u.ast
            .items
            .iter()
            .any(|i| matches!(i.kind, TopItemKind::Spec(_)))
    });
    let mut map = ResolutionMap::default();
    for ((u, imports), item_scopes) in units.iter_mut().zip(scopes).zip(item_scopes) {
        u.ast.origin = Some(ModuleSource {
            module: u.module_key.clone(),
            file: u.path.clone(),
        });
        map.modules.insert(u.path.clone(), u.module_key.clone());
        if !u.dep_aliases.is_empty() {
            map.dependencies
                .entry(package(&u.module_key).into())
                .or_insert_with(|| u.dep_aliases.clone());
        }
        if has_specs || u.ast.std_module.is_some() {
            for i in &mut u.ast.imports {
                if i.path.segments.first().is_some_and(|s| s.name == "std")
                    && let Some(t) = import_target(&imports, i)
                {
                    t.annotate(i);
                }
            }
        }
        let mut binder = Bind {
            file: &u.path,
            module: &u.module_key,
            imports: &imports,
            symbols: &symbols,
            locals: BTreeSet::new(),
            type_params: BTreeSet::new(),
            shadows: BTreeSet::new(),
            dependencies: &u.dep_aliases,
            member_scope: BTreeMap::new(),
            spec_scope: String::new(),
            local_member_reads: Default::default(),
            scoped_imports: None,
            self_type: None,
            unbound_values: Default::default(),
            local_values: Default::default(),
            lock_reads: Default::default(),
            references: Default::default(),
        };
        for item in &mut u.ast.items {
            binder.scoped_imports = item_scopes.get(&item.span.start);
            let track = has_specs
                && matches!(
                    item.kind,
                    TopItemKind::Spec(_)
                        | TopItemKind::GhostFn(_)
                        | TopItemKind::Const(_)
                        | TopItemKind::TypeAlias(_)
                        | TopItemKind::Struct(_)
                        | TopItemKind::Enum(_)
                );
            *binder.lock_reads.get_mut() = track.then(BTreeSet::new);
            binder
                .item(item)
                .and_then(|()| binder.check_surface(item))
                .map_err(|e| error(format!("{} (in {})", e.message, u.path.display())))?;
            if let Some(reads) = binder.lock_reads.take() {
                u.ast
                    .lock_reads
                    .insert(item.span.start, reads.into_iter().collect());
            }
        }
        u.ast.unbound_values = Some(binder.unbound_values);
        u.ast.local_values = binder.local_values;
        let references = binder.references.into_inner();
        if !references.is_empty() {
            map.references.insert(u.path.clone(), references);
        }
        if !imports.is_empty() {
            map.imports.insert(u.path.clone(), imports);
        }
    }
    map.exports = symbols.exports;
    check_external_symbols(units)?;
    Ok(map)
}

/// C imports and their contract wrappers use fixed spellings in the object file.
fn check_external_symbols(units: &[BoundUnit]) -> Result<(), ManifestError> {
    let mut fixed = BTreeMap::new();
    let conflict =
        |symbol: &str, (first, a): (&Path, Span), (second, b): (&Path, Span)| ManifestError {
            code: "E0319",
            message: format!(
                "duplicate external symbol `{symbol}` at {}:{}..{} and {}:{}..{}",
                first.display(),
                a.start,
                a.end,
                second.display(),
                b.start,
                b.end
            ),
        };
    for unit in units {
        for item in &unit.ast.items {
            if let TopItemKind::ExternBlock(block) = &item.kind {
                for sig in &block.fns {
                    let c = block.link_names.get(&sig.name).unwrap_or(&sig.name);
                    let loc = (unit.path.as_path(), sig.span);
                    for symbol in [c.clone(), format!("trout_ffi_{c}")] {
                        if let Some(first) = fixed.insert(symbol.clone(), loc) {
                            return Err(conflict(&symbol, first, loc));
                        }
                    }
                }
            }
        }
    }
    if fixed.is_empty() {
        return Ok(());
    }
    let names = crate::callable_keys::CallableNames::index(units.iter().map(|u| &u.ast));
    for unit in units {
        let check = |linkage: &str, span| {
            let symbol = format!("trout_{linkage}");
            match fixed.get(&symbol) {
                Some(&first) => Err(conflict(&symbol, first, (unit.path.as_path(), span))),
                None => Ok(()),
            }
        };
        for item in &unit.ast.items {
            match &item.kind {
                TopItemKind::Fn(f) => check(&f.sig.name, f.sig.span)?,
                TopItemKind::Impl(imp) => {
                    for m in &imp.members {
                        if let ImplMemberKind::Fn(f) = &m.kind
                            && !crate::callable_keys::has_receiver(&f.sig)
                        {
                            check(&names.static_member_linkage(imp, &f.sig.name), f.sig.span)?;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    Ok(())
}
// Resolve transparent aliases to concrete standard structs in their defining
// module. All later phases then see the original type, including its inherent
// methods, spec implementations, region, and linear-handle restrictions.
fn struct_aliases(
    units: &[BoundUnit],
    scopes: &[FileImports],
    symbols: &Symbols,
) -> Result<BTreeMap<String, String>, ManifestError> {
    let mut structs = BTreeSet::new();
    let mut direct = BTreeMap::new();
    for (u, imports) in units.iter().zip(scopes) {
        let file = &u.ast;
        let Some(module) = &file.std_module else {
            continue;
        };
        let binder = Bind {
            file: &u.path,
            module,
            imports,
            symbols,
            dependencies: &u.dep_aliases,
            member_scope: BTreeMap::new(),
            spec_scope: String::new(),
            local_member_reads: Default::default(),
            scoped_imports: None,
            self_type: None,
            unbound_values: Default::default(),
            local_values: Default::default(),
            lock_reads: Default::default(),
            references: Default::default(),
            locals: BTreeSet::new(),
            type_params: BTreeSet::new(),
            shadows: BTreeSet::new(),
        };
        for item in &file.items {
            match &item.kind {
                TopItemKind::Struct(d) if item.visibility.is_public() && d.generics.is_empty() => {
                    structs.insert(qualified(module, &d.name));
                }
                TopItemKind::TypeAlias(d) if d.generics.is_empty() => {
                    if let Some(TypeExpr {
                        kind:
                            TypeKind::Named {
                                path,
                                args,
                                member: None,
                                region: None,
                            },
                        ..
                    }) = &d.target
                        && args.is_empty()
                    {
                        let mut target = path.clone();
                        binder.resolve_path(&mut target, Space::Type)?;
                        if target.segments.len() == 1 {
                            direct
                                .insert(qualified(module, &d.name), target.last_ident().to_owned());
                        }
                    }
                }
                _ => {}
            }
        }
    }
    let mut resolved = BTreeMap::new();
    for (alias, target) in &direct {
        let mut name = target;
        let mut seen = BTreeSet::new();
        while let Some(next) = direct.get(name) {
            if !seen.insert(name) {
                return Err(error(format!("cyclic standard type alias {alias}")));
            }
            name = next;
        }
        if structs.contains(name) {
            resolved.insert(alias.clone(), name.clone());
        }
    }
    Ok(resolved)
}
struct Bind<'a> {
    file: &'a Path,
    module: &'a str,
    member_scope: BTreeMap<String, trout_syntax::ast::Path>,
    spec_scope: String,
    local_member_reads: RefCell<BTreeMap<(usize, usize), Arc<SpecItem>>>,
    locals: BTreeSet<String>,
    type_params: BTreeSet<String>,
    /// Locals of the current function that hold a callback and have the name of a function.
    shadows: BTreeSet<String>,
    imports: &'a FileImports,
    scoped_imports: Option<&'a FileImports>,
    /// What `Self` means in the current impl.
    self_type: Option<TypeExpr>,
    unbound_values: BTreeSet<usize>,
    local_values: BTreeSet<usize>,
    lock_reads: RefCell<Option<BTreeSet<LockRead>>>,
    dependencies: &'a BTreeMap<String, String>,
    references: RefCell<BTreeMap<(usize, usize), Reference>>,
    symbols: &'a Symbols,
}
fn qualified(module: &str, name: &str) -> String {
    let encoded = module
        .split("::")
        .chain(std::iter::once(name))
        .map(|s| {
            if s.contains("::") || s.contains("__") || s.starts_with('_') || s.ends_with('_') {
                format!(
                    "{}x{}",
                    s.len(),
                    s.as_bytes()
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect::<String>()
                )
            } else {
                s.to_owned()
            }
        })
        .collect::<Vec<_>>();
    encoded.join("__")
}
impl Bind<'_> {
    fn local(&self, name: &mut String, space: Space) {
        if self.symbols.modules[self.module]
            .names
            .get(name)
            .is_some_and(|ds| ds.iter().any(|d| d.kind.space() == space))
        {
            *name = self.symbols.linked(self.module, name, space);
        }
    }
    fn binding(&self, name: &str, space: Space) -> Option<&ImportTarget> {
        self.scoped_imports
            .into_iter()
            .chain([self.imports])
            .filter_map(|s| s.get(name))
            .flatten()
            .chain(
                (!self.symbols.exports.is_empty())
                    .then(|| {
                        self.symbols
                            .exports
                            .get(&format!("{}::{name}", self.module))
                    })
                    .flatten()
                    .map(|e| &e.target),
            )
            .find(|b| {
                b.declaration
                    .as_ref()
                    .is_none_or(|d| d.kind.space() == space)
            })
    }
    fn reference(&self, name: &mut String, space: Space, span: Span) {
        if let Some(binding) = self.binding(name, space)
            && let Some(member) = &binding.declaration
        {
            self.record(member, span, 0);
            *name = self.symbols.linked(&binding.module, &member.name, space);
        } else {
            if let Some(d) = self.symbols.modules[self.module]
                .names
                .get(name)
                .and_then(|ds| {
                    let mut matches = ds.iter().filter(|d| d.kind.space() == space);
                    let first = matches.next()?;
                    matches.next().is_none().then_some(first)
                })
            {
                self.record(d, span, 0);
            }
            self.local(name, space);
        }
        self.read_lock_name(space, name);
    }
    fn read_lock_name(&self, space: Space, symbol: &str) {
        if let Some(reads) = self.lock_reads.borrow_mut().as_mut() {
            reads.insert(match space {
                Space::Type => LockRead::Type(symbol.to_owned()),
                Space::Value => LockRead::Value(symbol.to_owned()),
            });
        }
    }
    fn local_spec_member(&self, name: &str, space: Space, span: Span) -> bool {
        if self.spec_scope.is_empty() {
            return false;
        }
        let member = self.symbols.modules[self.module]
            .spec_items
            .get(&self.spec_scope)
            .and_then(|members| members.get(name))
            .filter(|member| member.space == space);
        if let Some(member) = member {
            self.local_member_reads
                .borrow_mut()
                .insert((span.start, span.end), member.clone());
        }
        member.is_some()
    }
    fn path(&self, p: &mut trout_syntax::ast::Path, space: Space) -> Result<(), ManifestError> {
        self.resolve_path(p, space)?;
        if let Some(head) = p.segments.first_mut()
            && let Some(target) = self.symbols.struct_aliases.get(&head.name)
        {
            head.name.clone_from(target);
        }
        Ok(())
    }

    fn resolve_path(
        &self,
        p: &mut trout_syntax::ast::Path,
        space: Space,
    ) -> Result<(), ManifestError> {
        if p.segments.iter().any(|s| reserved(&s.name)) {
            return Err(error("internal symbols must be accessed through an import"));
        }
        let Some(first) = p.segments.first() else {
            return Ok(());
        };
        let names_type = space == Space::Type
            || p.segments.get(1).is_some_and(|s| {
                s.sep == PathSep::ColonColon || !self.locals.contains(&first.name)
            });
        if names_type && self.type_params.contains(&first.name) {
            self.mark_type(&mut p.segments[0].name);
            return Ok(());
        }
        let module = &self.symbols.modules[self.module];
        let local_member = self.local_spec_member(&first.name, space, p.span);
        if (space == Space::Type || p.segments.len() > 1)
            && let Some(owners) = module.nested_types.get(&first.name)
        {
            if owners.contains(&self.spec_scope) {
                p.segments[0].name = nested_type(self.module, &self.spec_scope, &first.name);
                return Ok(());
            }
            if self.binding(&first.name, Space::Type).is_none()
                && !module.names.contains_key(&first.name)
            {
                return Err(error(format!(
                    "unresolved type {}; qualify it with its declaring spec at {}..{}",
                    first.name, p.span.start, p.span.end
                )));
            }
        }
        if p.segments.len() == 1 {
            if local_member {
                return Ok(());
            }
            if space == Space::Type && self.foreign_type(&first.name) {
                return Err(error(format!(
                    "unresolved type `{}` in {} at {}..{}; import it from its declaring module",
                    first.name, self.module, p.span.start, p.span.end
                )));
            }
            self.reference(&mut p.segments[0].name, space, p.span);
            return Ok(());
        }
        let head = first.name.as_str();
        let names: Vec<&str> = p.segments.iter().map(|s| s.name.as_str()).collect();
        let pkg = package(self.module);
        if let Some((spec, end)) = self.spec_prefix(self.module, &names) {
            return self.associated(p, self.module, &spec, end, space);
        }
        let (mut owner, start) = if let Some(binding) = self.binding(head, Space::Type) {
            if let Some(member) = &binding.declaration {
                return self.associated(p, &binding.module, &member.name, 1, space);
            }
            (binding.module.clone(), 1)
        } else if self.symbols.modules[self.module]
            .names
            .get(head)
            .is_some_and(|ds| ds.iter().any(|d| d.kind.space() == Space::Type))
        {
            let name = head.to_owned();
            return self.associated(p, self.module, &name, 1, space);
        } else if let Some(member) = fmt_member(p) {
            return self.member_path(p, "std::fmt", member, p.segments.len(), space);
        } else if head == "std" {
            ("std".to_owned(), 1)
        } else if let Some(dep) = self.dependencies.get(head) {
            (dep.clone(), 1)
        } else {
            (pkg.to_owned(), 0)
        };
        // Resolve the longest exact module prefix, including directory-only prefixes.
        let mut found = (start != 0).then(|| (owner.clone(), start));
        for (i, segment) in names[..names.len() - 1].iter().enumerate().skip(start) {
            owner.push_str("::");
            owner.push_str(segment);
            if let Some(export) = self.symbols.exports.get(&owner)
                && export.target.declaration.is_none()
            {
                owner.clone_from(&export.target.module);
            }
            if self.symbols.modules.contains_key(&owner) {
                found = Some((owner.clone(), i + 1));
            }
        }
        let Some((owner, next)) = found else {
            if self.foreign_type(head)
                || (space == Space::Type && p.segments.iter().any(|s| s.sep == PathSep::ColonColon))
            {
                return Err(error(format!(
                    "unresolved type qualifier in {} at {}..{}",
                    p.display_str(),
                    p.span.start,
                    p.span.end
                )));
            }
            return Ok(());
        };
        if head == "std"
            && !self
                .scoped_imports
                .into_iter()
                .chain([self.imports])
                .flat_map(|s| s.values().flatten())
                .any(|b| b.module == owner)
            && owner != self.module
        {
            return Err(error(format!("missing use {owner}")));
        }
        if let Some((spec, end)) = self.spec_prefix(&owner, &names[next..]) {
            return self.member_path(p, &owner, &spec, next + end, space);
        }
        let name = names[next].to_owned();
        self.member_path(p, &owner, &name, next + 1, space)
    }

    fn foreign_type(&self, name: &str) -> bool {
        self.symbols.project_types.contains(name)
            && !builtin_type(name)
            && self.binding(name, Space::Type).is_none()
            && !self.symbols.modules[self.module]
                .names
                .get(name)
                .is_some_and(|decls| decls.iter().any(|d| d.kind.space() == Space::Type))
    }

    fn spec_prefix(&self, owner: &str, segments: &[&str]) -> Option<(String, usize)> {
        let module = self.symbols.modules.get(owner)?;
        if !module.spec_prefixes.contains(*segments.first()?) {
            return None;
        }
        (2..=segments.len()).rev().find_map(|end| {
            let key = segments[..end].join("::");
            module.names.get(&key).map(|_| (key, end))
        })
    }

    fn record(&self, declaration: &Arc<DeclarationTarget>, span: Span, remaining_segments: usize) {
        if self.lock_reads.borrow().is_some() {
            self.read_lock_name(
                declaration.kind.space(),
                &self.symbols.linked(
                    &declaration.module,
                    &declaration.name,
                    declaration.kind.space(),
                ),
            );
        }
        self.references.borrow_mut().insert(
            (span.start, span.end),
            Reference {
                declaration: declaration.clone(),
                remaining_segments,
                member: None,
            },
        );
    }

    fn member_path(
        &self,
        p: &mut trout_syntax::ast::Path,
        owner: &str,
        member: &str,
        end: usize,
        space: Space,
    ) -> Result<(), ManifestError> {
        if !self.symbols.exports.is_empty()
            && let Some(export) = self.symbols.exports.get(&format!("{owner}::{member}"))
            && let Some(d) = &export.target.declaration
        {
            let expected = if end < p.segments.len() {
                Space::Type
            } else {
                space
            };
            if d.kind.space() != expected {
                return Err(error(format!(
                    "wrong namespace for {owner}::{member} at {}..{}",
                    p.span.start, p.span.end
                )));
            }
            self.record(d, p.span, p.segments.len() - end);
            if end == p.segments.len()
                && let Some(path) = self.variant_path(d, p.span)
            {
                *p = path;
                return Ok(());
            }
            return self.associated(p, &d.module, &d.name, end, space);
        }
        let declaration = self
            .symbols
            .visible(
                self.module,
                owner,
                member,
                Some(if end < p.segments.len() {
                    Space::Type
                } else {
                    space
                }),
            )
            .map_err(|e| error(format!("{} at {}..{}", e.message, p.span.start, p.span.end)))?;
        self.record(declaration, p.span, p.segments.len() - end);
        if end == p.segments.len()
            && let Some(path) = self.variant_path(declaration, p.span)
        {
            *p = path;
            return Ok(());
        }
        self.associated(p, owner, member, end, space)
    }
    fn variant_path(
        &self,
        declaration: &DeclarationTarget,
        span: Span,
    ) -> Option<trout_syntax::ast::Path> {
        let owner = declaration.enum_owner.as_ref()?;
        Some(trout_syntax::ast::Path {
            span,
            segments: vec![
                PathSegment {
                    name: self.symbols.linked(&declaration.module, owner, Space::Type),
                    sep: PathSep::None,
                },
                PathSegment {
                    name: self.symbols.linked(
                        &declaration.module,
                        &declaration.name,
                        declaration.kind.space(),
                    ),
                    sep: PathSep::ColonColon,
                },
            ],
        })
    }
    fn associated(
        &self,
        p: &mut trout_syntax::ast::Path,
        owner: &str,
        name: &str,
        end: usize,
        space: Space,
    ) -> Result<(), ManifestError> {
        let remaining = p.segments.len() - end;
        // Associated paths record the owning type. Its member keeps its exact suffix.
        if remaining > 0
            && let Some(decl) = self.symbols.modules[owner]
                .names
                .get(name)
                .and_then(|ds| ds.iter().find(|d| d.kind.space() == Space::Type))
        {
            self.record(decl, p.span, remaining);
            if let Some(m) = self.symbols.modules[owner]
                .spec_items
                .get(name)
                .and_then(|items| items.get(&p.segments[end].name))
            {
                if !m.visibility.accessible_from(owner, self.module) {
                    return Err(error(format!(
                        "inaccessible member {} at {}..{}; defined at {}:{}..{}",
                        m.name,
                        p.span.start,
                        p.span.end,
                        m.file.display(),
                        m.span.start,
                        m.span.end
                    )));
                }
                self.references
                    .borrow_mut()
                    .get_mut(&(p.span.start, p.span.end))
                    .expect("recorded owner")
                    .member = Some(m.clone());
            }
        }
        if (space == Space::Type || remaining > 1)
            && let Some(member) = p.segments.get(end)
            && self.symbols.modules[owner]
                .nested_types
                .get(&member.name)
                .is_some_and(|specs| specs.contains(name))
        {
            let linked = nested_type(owner, name, &member.name);
            p.segments.splice(
                ..=end,
                [PathSegment {
                    name: linked,
                    sep: PathSep::None,
                }],
            );
            return Ok(());
        }
        let linked =
            self.symbols
                .linked(owner, name, if remaining > 0 { Space::Type } else { space });
        if linked.contains("::") {
            // A local dotted spec retains its declared path in reports and spec locks.
            p.segments.splice(
                ..end,
                linked.split("::").enumerate().map(|(i, name)| PathSegment {
                    name: name.into(),
                    sep: if i == 0 { PathSep::None } else { PathSep::Dot },
                }),
            );
            return Ok(());
        }
        p.segments.splice(
            ..end,
            [PathSegment {
                name: linked,
                sep: PathSep::None,
            }],
        );
        if let [_, variant] = p.segments.as_mut_slice()
            && self.symbols.modules[owner]
                .variants
                .contains(&(name.to_owned(), variant.name.clone()))
        {
            variant.name = self.symbols.linked(owner, &variant.name, Space::Value);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stdlib::logical_path;
    use trout_syntax::parse_source;

    fn module(name: &str, source: &str) -> BoundUnit {
        let mut file = parse_source(source).unwrap();
        file.std_module = Some(name.into());
        BoundUnit {
            path: logical_path(name),
            source: source.into(),
            ast: file,
            module_key: name.into(),
            is_dependency: false,
            dep_aliases: Default::default(),
        }
    }

    #[test]
    fn chained_struct_aliases_bind_to_the_original_declaration() {
        let mut units = vec![
            module("std::storage", "pub struct Handle { n: i64 }"),
            module(
                "std::io",
                "use std::storage as s\npub type Handle = s::Handle",
            ),
            module("std::api", "use std::io\npub type Reader = io::Handle"),
        ];
        let mut consumer =
            parse_source("use std::api\nfn me(r: api::Reader) -> api::Reader { r }").unwrap();
        units.push(BoundUnit {
            path: "main.tr".into(),
            source: String::new(),
            ast: consumer,
            module_key: "app".into(),
            is_dependency: false,
            dep_aliases: Default::default(),
        });
        workspace(&mut units).unwrap();
        consumer = units.pop().unwrap().ast;
        let TopItemKind::Fn(f) = &consumer.items[0].kind else {
            panic!()
        };
        let Some(TypeExpr {
            kind: TypeKind::Named { path, .. },
            ..
        }) = &f.sig.ret_type
        else {
            panic!()
        };
        assert_eq!(path.last_ident(), "std__storage__Handle");
    }

    #[test]
    fn aliases_check_visibility_and_reject_cycles() {
        let mut units = vec![
            module("std::storage", "struct Hidden { n: i64 }"),
            module(
                "std::io",
                "use std::storage\npub type Handle = storage::Hidden",
            ),
        ];
        assert!(
            workspace(&mut units)
                .err()
                .unwrap()
                .message
                .contains("private standard symbol std::storage::Hidden")
        );
        let cycle = module("std::io", "pub type A = B\npub type B = A");
        assert!(
            workspace(&mut [cycle])
                .err()
                .unwrap()
                .message
                .contains("cyclic standard type alias")
        );
    }
}
