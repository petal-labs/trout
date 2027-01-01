//! Resolve the reserved toolchain namespace independently of package search paths.
use crate::manifest::ManifestError;
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::{Path, PathBuf},
};
use trout_syntax::{ast::*, documents::parse_document};

pub use crate::imports::{FileImports, ImportMap, ImportTarget, ResolutionMap};
use crate::pkg::bind::BoundUnit;

pub type SourceUnit = (PathBuf, String, SourceFile);
const BUNDLED: &[(&str, &str)] = include!(concat!(env!("OUT_DIR"), "/std.rs"));
pub fn error(message: impl Into<String>) -> ManifestError {
    ManifestError {
        code: "E0150",
        message: message.into(),
    }
}
pub(crate) fn import_path(i: &Import) -> String {
    i.path
        .segments
        .iter()
        .map(|s| s.name.as_str())
        .collect::<Vec<_>>()
        .join("::")
}
fn discovery() -> Option<PathBuf> {
    if let Some(path) = env::var_os("TROUT_STD_PATH") {
        return Some(PathBuf::from(path));
    }
    let exe = env::current_exe().ok()?;
    let bin = exe.parent()?;
    [
        bin.join("std"),
        bin.parent()?.join("share/trout/std"),
        bin.parent()?.join("std"),
    ]
    .into_iter()
    .find(|p| p.is_dir())
}
pub fn logical_path(name: &str) -> PathBuf {
    PathBuf::from("<std>")
        .join(name.trim_start_matches("std::").replace("::", "/"))
        .with_extension("tr")
}
/// Name a file as a std module. With an installed std root the path decides;
/// otherwise a file is std only if it sits under a `std/` directory and its text
/// equals the embedded copy, so identity never depends on where this binary was built.
fn physical_name(path: &Path, source: &str, canonical_root: Option<&Path>) -> Option<String> {
    let path = path.canonicalize().ok()?;
    let rel = match canonical_root {
        Some(root) => path.strip_prefix(root).ok()?.to_owned(),
        None => path.ancestors().skip(1).find_map(|dir| {
            if dir.file_name()? != "std" {
                return None;
            }
            let rel = path
                .strip_prefix(dir)
                .ok()?
                .iter()
                .map(|s| s.to_str())
                .collect::<Option<Vec<_>>>()?
                .join("/");
            BUNDLED
                .iter()
                .any(|(name, text)| *name == rel && *text == source)
                .then(|| PathBuf::from(rel))
        })?,
    };
    let rel = rel.with_extension("");
    let mut parts: Vec<_> = rel.iter().map(|s| s.to_str()).collect::<Option<_>>()?;
    if parts.last() == Some(&"mod") {
        parts.pop();
    }
    Some(format!("std::{}", parts.join("::")))
}
#[derive(Default)]
struct Library {
    directory_entries: crate::manifest::DirectoryEntries,
    root: Option<PathBuf>,
    modules: BTreeMap<String, SourceUnit>,
    explicit: BTreeMap<String, usize>,
}
impl Library {
    fn source_path(&mut self, name: &str) -> Result<Option<PathBuf>, ManifestError> {
        let suffix = name
            .strip_prefix("std::")
            .ok_or_else(|| error("expected std::module"))?;
        if suffix
            .split("::")
            .any(|s| s.is_empty() || !s.chars().all(|c| c == '_' || c.is_alphanumeric()))
        {
            return Err(error("invalid standard module path"));
        }
        if let Some(root) = &self.root {
            return self.directory_entries.locate_module(suffix, root);
        }
        let rel = suffix.replace("::", "/");
        let mut found = None;
        for file in [format!("{rel}.tr"), format!("{rel}/mod.tr")] {
            if BUNDLED.iter().any(|(key, _)| *key == file) {
                if found.is_some() {
                    return Err(error(format!("competing bundled files for {name}")));
                }
                found = Some(file.into());
            }
        }
        Ok(found)
    }
    fn source<'a>(
        &'a mut self,
        name: &str,
        inputs: &'a [BoundUnit],
    ) -> Result<Option<(&'a Path, &'a SourceFile)>, ManifestError> {
        if let Some(&idx) = self.explicit.get(name) {
            return Ok(Some((&inputs[idx].path, &inputs[idx].ast)));
        }
        if !self.modules.contains_key(name) {
            let Some(path) = self.source_path(name)? else {
                return Ok(None);
            };
            let source = if self.root.is_some() {
                fs::read_to_string(&path)
                    .map_err(|e| error(format!("reading {}: {e}", path.display())))?
            } else {
                BUNDLED
                    .iter()
                    .find(|(file, _)| Path::new(file) == path)
                    .expect("selected bundled file")
                    .1
                    .to_owned()
            };
            let mut ast = parse_document(&path, &source).map_err(|e| {
                error(format!(
                    "{}:{}..{}: {}",
                    path.display(),
                    e.span.start,
                    e.span.end,
                    e.message
                ))
            })?;
            ast.std_module = Some(name.to_owned());
            prelude(&mut ast);
            self.modules
                .insert(name.to_owned(), (logical_path(name), source, ast));
        }
        let (path, _, ast) = &self.modules[name];
        Ok(Some((path, ast)))
    }

    fn discover(
        &mut self,
        inputs: &[BoundUnit],
        extra: crate::manifest::ModuleRequests,
    ) -> Result<BTreeSet<String>, ManifestError> {
        let mut requests = extra
            .into_iter()
            .map(|(path, (from, span))| (format!("std::{path}"), from, span))
            .collect();
        fn enqueue(
            requests: &mut std::collections::VecDeque<(String, PathBuf, trout_syntax::Span)>,
            path: &Path,
            ast: &SourceFile,
        ) -> Result<(), ManifestError> {
            for import in ast.module_imports() {
                let name = import_path(import);
                if name.starts_with("std::") {
                    requests.push_back((name, path.to_owned(), import.span));
                } else if ast.std_module.is_some() {
                    return Err(error(format!(
                        "standard module cannot import project path {name} at {}:{}..{}",
                        path.display(),
                        import.span.start,
                        import.span.end
                    )));
                }
            }
            Ok(())
        }
        for input in inputs {
            enqueue(&mut requests, &input.path, &input.ast)?;
        }
        let mut selected: BTreeSet<_> = self.explicit.keys().cloned().collect();
        let mut resolved = BTreeSet::new();
        let mut chains = BTreeMap::<String, BTreeSet<(PathBuf, usize)>>::new();
        while let Some((name, from, span)) = requests.pop_front() {
            if !resolved.insert(name.clone()) {
                continue;
            }
            let exact = self.source(&name, inputs)?.map(|(p, _)| p.to_owned());
            let (parent, leaf) = name.rsplit_once("::").expect("std module path");
            let parent_source = if parent != "std" {
                self.source(parent, inputs)?
            } else {
                None
            };
            if let Some((parent_file, ast)) = parent_source
                && let Some(file) = &exact
                && let Some(declaration) = crate::imports::declaration_span(ast, leaf)
            {
                return Err(error(format!(
                    "ambiguous import {name} at {}:{}..{}: module {} and declaration {}:{}",
                    from.display(),
                    span.start,
                    span.end,
                    file.display(),
                    parent_file.display(),
                    declaration.start
                )));
            }
            let owner = if exact.is_some() {
                name.as_str()
            } else if parent_source.is_some() {
                parent
            } else {
                // An exported standard module can also name one of its descendants.
                let mut prefix = parent;
                let mut redirect = None;
                while let Some((module, alias)) = prefix.rsplit_once("::") {
                    if module != "std"
                        && let Some((file, ast)) = self.source(module, inputs)?
                        && let Some(export) = ast.imports.iter().find(|i| {
                            i.reexport && i.alias.as_deref().unwrap_or(i.path.last_ident()) == alias
                        })
                    {
                        redirect = Some((
                            module.to_owned(),
                            format!("{}{}", import_path(export), &name[prefix.len()..]),
                            file.to_owned(),
                            export.span,
                        ));
                        break;
                    }
                    prefix = module;
                }
                if let Some((module, target, file, site)) = redirect {
                    let mut chain = chains.remove(&name).unwrap_or_default();
                    if !chain.insert((file.clone(), site.start)) {
                        return Err(error(format!(
                            "cyclic public export in {name} at {}:{}..{}",
                            file.display(),
                            site.start,
                            site.end
                        )));
                    }
                    if !target.starts_with("std::") {
                        return Err(error(format!(
                            "standard module cannot import project path {target} at {}:{}..{}",
                            file.display(),
                            site.start,
                            site.end
                        )));
                    }
                    chains.insert(target.clone(), chain);
                    requests.push_back((module, from, span));
                    requests.push_back((target, file, site));
                    continue;
                }
                return Err(error(format!(
                    "unresolved standard module `{name}` at {}:{}..{}",
                    from.display(),
                    span.start,
                    span.end
                )));
            };
            if selected.insert(owner.to_owned()) {
                let (path, _, ast) = &self.modules[owner];
                enqueue(&mut requests, path, ast)?;
            }
        }
        Ok(selected)
    }
}
pub(crate) fn fmt_member(p: &trout_syntax::ast::Path) -> Option<&'static str> {
    let [namespace, method] = p.segments.as_slice() else {
        return None;
    };
    match (namespace.name.as_str(), method.name.as_str()) {
        ("fmt", "concat") => Some("concat"),
        ("fmt", "concat_i64") => Some("concat_i64"),
        ("fmt", "concat_u64") => Some("concat_u64"),
        ("u64", "parse") => Some("parse_u64"),
        ("i64", "parse") => Some("parse_i64"),
        ("f64", "parse") => Some("parse_f64"),
        _ => None,
    }
}
pub fn needs_link(ast: &SourceFile) -> bool {
    ast.module_imports()
        .any(|i| import_path(i).starts_with("std::"))
        || ast.items.iter().any(|item| match &item.kind {
            TopItemKind::Struct(d) => crate::imports::builtin_type(&d.name),
            TopItemKind::Enum(d) => crate::imports::builtin_type(&d.name),
            TopItemKind::TypeAlias(d) => crate::imports::builtin_type(&d.name),
            TopItemKind::Spec(d) => {
                crate::imports::builtin_type(&d.path.owner_key())
                    || d.members.iter().any(|m| match &m.kind {
                        SpecMemberKind::Struct(d) => crate::imports::builtin_type(&d.name),
                        SpecMemberKind::Enum(d) => crate::imports::builtin_type(&d.name),
                        _ => false,
                    })
            }
            _ => false,
        })
        || needs_fmt(ast)
}
fn needs_fmt(ast: &SourceFile) -> bool {
    let explicit_fmt = ast
        .imports
        .iter()
        .any(|i| i.alias.as_deref().unwrap_or(i.path.last_ident()) == "fmt");
    let mut needed = false;
    for d in trout_syntax::visit::functions(ast) {
        trout_syntax::visit::block(&d.body, &mut |e| {
            if let ExprKind::Call { callee, .. } = &e.kind
                && let ExprKind::Path(p) = &callee.kind
            {
                needed |= fmt_member(p).is_some() && !(explicit_fmt && p.segments[0].name == "fmt");
            }
        });
    }
    needed
}
fn prelude(ast: &mut SourceFile) {
    if ast.std_module.as_deref() == Some("std::fmt")
        || !needs_fmt(ast)
        || ast.imports.iter().any(|i| import_path(i) == "std::fmt")
    {
        return;
    }
    let span = trout_syntax::span::Span { start: 0, end: 0 };
    ast.imports.push(Import {
        group: None,
        reexport: false,
        resolved: None,
        comments: vec![],
        alias: None,
        span,
        path: trout_syntax::ast::Path {
            span,
            segments: vec![
                PathSegment {
                    name: "std".into(),
                    sep: PathSep::None,
                },
                PathSegment {
                    name: "fmt".into(),
                    sep: PathSep::ColonColon,
                },
            ],
        },
    });
}
/// Link selected inputs with just their reachable standard modules. Path aliases,
/// diagnostics and source spans are preserved; internal names never depend on installation paths.
pub fn link(inputs: Vec<SourceUnit>) -> Result<Vec<SourceUnit>, ManifestError> {
    let entry = inputs.first().map(|u| u.0.clone()).unwrap_or_default();
    Ok(link_local(inputs, &entry, "<loose>")?.0)
}

pub(crate) fn module_key(
    package: &str,
    path: &Path,
    entry: &Path,
) -> Result<String, ManifestError> {
    let parts = crate::identity::module_segments(path, entry).map_err(error)?;
    Ok(std::iter::once(package)
        .chain(parts.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join("::"))
}

pub fn link_local(
    inputs: Vec<SourceUnit>,
    entry: &Path,
    package: &str,
) -> Result<(Vec<SourceUnit>, ResolutionMap), ManifestError> {
    link_local_with_requests(inputs, entry, package, Default::default())
}

pub(crate) fn link_local_with_requests(
    inputs: Vec<SourceUnit>,
    entry: &Path,
    package: &str,
    extra: crate::manifest::ModuleRequests,
) -> Result<(Vec<SourceUnit>, ResolutionMap), ManifestError> {
    let entry = crate::identity::disk_path(entry);
    let aliases = std::sync::Arc::default();
    let mut units = Vec::with_capacity(inputs.len());
    for (path, source, ast) in inputs {
        let module_key = module_key(package, &crate::identity::disk_path(&path), &entry)?;
        units.push(BoundUnit {
            path,
            source,
            ast,
            module_key,
            dep_aliases: std::sync::Arc::clone(&aliases),
            is_dependency: false,
        });
    }
    link_bound(units, extra)
}

pub(crate) fn link_bound(
    mut inputs: Vec<BoundUnit>,
    extra: crate::manifest::ModuleRequests,
) -> Result<(Vec<SourceUnit>, ResolutionMap), ManifestError> {
    let mut library = Library {
        root: discovery(),
        ..Library::default()
    };
    let root = library.root.as_deref().and_then(|p| p.canonicalize().ok());
    for (idx, unit) in inputs.iter_mut().enumerate() {
        if unit.ast.std_module.is_none() {
            unit.ast.std_module = physical_name(&unit.path, &unit.source, root.as_deref());
        }
        if let Some(name) = &unit.ast.std_module {
            unit.module_key.clone_from(name);
            library.explicit.insert(name.clone(), idx);
        }
        prelude(&mut unit.ast);
    }
    let selected = library.discover(&inputs, extra)?;
    let aliases = std::sync::Arc::default();
    for (name, (path, source, ast)) in library.modules {
        if selected.contains(&name) {
            inputs.push(BoundUnit {
                path,
                source,
                ast,
                module_key: name,
                dep_aliases: std::sync::Arc::clone(&aliases),
                is_dependency: false,
            });
        }
    }
    for unit in &mut inputs {
        if let Some(module) = &unit.ast.std_module {
            let path = module.trim_start_matches("std::").replace("::", "/");
            let file = format!("{path}.tr");
            let directory = format!("{path}/mod.tr");
            unit.ast.bundled_std = BUNDLED.iter().any(|(name, text)| {
                (*name == file || *name == directory) && *text == unit.source.as_str()
            });
        }
    }
    let imports = crate::imports::workspace(&mut inputs)?;
    Ok((
        inputs
            .into_iter()
            .map(|u| (u.path, u.source, u.ast))
            .collect(),
        imports,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bundled(rel: &str) -> &'static str {
        BUNDLED
            .iter()
            .find(|(k, _)| *k == rel)
            .map(|(_, t)| *t)
            .unwrap_or_else(|| panic!("{rel} is not bundled"))
    }

    struct Scratch(PathBuf);
    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = env::temp_dir().join(format!("trout-stdlib-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }
        fn write(&self, rel: &str, text: &str) -> PathBuf {
            let p = self.0.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, text).unwrap();
            p
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn identical_copy_outside_repo_is_std() {
        let s = Scratch::new("identical");
        let text = bundled("hash.tr");
        let p = s.write("x/std/hash.tr", text);
        assert_eq!(physical_name(&p, text, None).as_deref(), Some("std::hash"));
    }

    #[test]
    fn edited_copy_is_not_std() {
        let s = Scratch::new("edited");
        let text = format!("{}\n// edited\n", bundled("hash.tr"));
        let p = s.write("x/std/hash.tr", &text);
        assert_eq!(physical_name(&p, &text, None), None);
    }

    #[test]
    fn nested_module_name() {
        let s = Scratch::new("nested");
        let text = bundled("hash/xx.tr");
        let p = s.write("std/hash/xx.tr", text);
        assert_eq!(
            physical_name(&p, text, None).as_deref(),
            Some("std::hash::xx")
        );
    }

    #[test]
    fn nested_std_dirs_pick_matching_ancestor() {
        let s = Scratch::new("ancestors");
        let text = bundled("hash.tr");
        let p = s.write("std/vendor/std/hash.tr", text);
        assert_eq!(physical_name(&p, text, None).as_deref(), Some("std::hash"));
    }

    #[test]
    fn file_outside_std_dir_is_not_std() {
        let s = Scratch::new("outside");
        let text = bundled("hash.tr");
        let p = s.write("src/hash.tr", text);
        assert_eq!(physical_name(&p, text, None), None);
    }

    #[test]
    fn explicit_root_unchanged() {
        let s = Scratch::new("root");
        let p = s.write("alt/foo/bar.tr", "anything");
        let root = s.0.join("alt").canonicalize().unwrap();
        assert_eq!(
            physical_name(&p, "anything", Some(&root)).as_deref(),
            Some("std::foo::bar")
        );
    }

    #[test]
    fn link_marks_identical_copy_bundled() {
        let s = Scratch::new("link");
        let text = bundled("hash.tr");
        let p = s.write("x/std/hash.tr", text);
        let ast = trout_syntax::parse_source(text).expect("bundled hash.tr parses");
        let units = link(vec![(p, text.to_string(), ast)]).expect("links");
        assert_eq!(units[0].2.std_module.as_deref(), Some("std::hash"));
        assert!(units[0].2.bundled_std);
    }
}
