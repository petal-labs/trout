//! Resolve the reserved toolchain namespace independently of package search paths.
use crate::manifest::ManifestError;
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::{Path, PathBuf},
};
use trout_syntax::{ast::*, parse_source};
mod bind;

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
fn physical_name(path: &Path, source: &str, root: Option<&Path>) -> Option<String> {
    let path = path.canonicalize().ok()?;
    let rel = match root {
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
    root: Option<PathBuf>,
    modules: BTreeMap<String, SourceUnit>,
    visiting: BTreeSet<String>,
}
impl Library {
    fn source(&self, name: &str) -> Result<(PathBuf, String), ManifestError> {
        let suffix = name
            .strip_prefix("std::")
            .ok_or_else(|| error("expected std::module"))?
            .replace("::", "/");
        if suffix
            .split('/')
            .any(|s| s.is_empty() || !s.chars().all(|c| c == '_' || c.is_alphanumeric()))
        {
            return Err(error("invalid standard module path"));
        }
        let candidates = [format!("{suffix}.tr"), format!("{suffix}/mod.tr")];
        if let Some(root) = &self.root {
            let root = root
                .canonicalize()
                .map_err(|e| error(format!("invalid standard library root: {e}")))?;
            for file in candidates {
                let path = root.join(file);
                match path.canonicalize() {
                    Ok(p) if p.starts_with(&root) => {
                        return fs::read_to_string(&p)
                            .map(|s| (p, s))
                            .map_err(|e| error(format!("reading {name}: {e}")));
                    }
                    Ok(_) => {
                        return Err(error(format!(
                            "{name} resolves outside the standard library"
                        )));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(error(format!("resolving {name}: {e}"))),
                }
            }
        } else {
            for file in candidates {
                if let Some((_, s)) = BUNDLED.iter().find(|(k, _)| *k == file) {
                    return Ok((logical_path(name), (*s).into()));
                }
            }
        }
        Err(error(format!("unresolved standard module `{name}`")))
    }
    fn visit(&mut self, name: &str) -> Result<(), ManifestError> {
        if self.modules.contains_key(name) {
            return Ok(());
        }
        if !self.visiting.insert(name.into()) {
            return Err(ManifestError {
                code: "E0151",
                message: format!("cyclic standard module import at {name}"),
            });
        }
        let (path, src) = self.source(name)?;
        let mut ast =
            parse_source(&src).map_err(|e| error(format!("{}: {}", path.display(), e.message)))?;
        ast.std_module = Some(name.into());
        prelude(&mut ast);
        self.dependencies(&ast)?;
        self.visiting.remove(name);
        self.modules
            .insert(name.into(), (logical_path(name), src, ast));
        Ok(())
    }
    fn dependencies(&mut self, ast: &SourceFile) -> Result<(), ManifestError> {
        for imp in &ast.imports {
            let name = import_path(imp);
            if name.starts_with("std::") {
                self.visit(&name)?;
            } else if ast.std_module.is_some() {
                return Err(error(format!(
                    "standard module cannot import project path {name}"
                )));
            }
        }
        Ok(())
    }
}
fn fmt_member(p: &trout_syntax::ast::Path) -> Option<&str> {
    let [namespace, method] = p.segments.as_slice() else {
        return None;
    };
    match (namespace.name.as_str(), method.name.as_str()) {
        ("fmt", n @ ("concat" | "concat_i64" | "concat_u64")) => Some(n),
        ("u64", "parse") => Some("parse_u64"),
        ("i64", "parse") => Some("parse_i64"),
        ("f64", "parse") => Some("parse_f64"),
        _ => None,
    }
}
pub fn needs_link(ast: &SourceFile) -> bool {
    ast.imports
        .iter()
        .any(|i| import_path(i).starts_with("std::"))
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
pub fn link(mut inputs: Vec<SourceUnit>) -> Result<Vec<SourceUnit>, ManifestError> {
    let mut library = Library {
        root: discovery(),
        ..Library::default()
    };
    // Every explicit input is tested against the same installation. If a configured
    // root is inaccessible, it cannot identify a physical std file.
    if let Ok(root) = library.root.as_deref().map(Path::canonicalize).transpose() {
        for (path, source, ast) in &mut inputs {
            if ast.std_module.is_none() {
                ast.std_module = physical_name(path, source, root.as_deref());
            }
        }
    }
    for (_, _, ast) in &mut inputs {
        prelude(ast);
        library.dependencies(ast)?;
    }
    let roots: BTreeSet<_> = inputs
        .iter()
        .filter_map(|(_, _, a)| a.std_module.clone())
        .collect();
    inputs.extend(
        library
            .modules
            .into_iter()
            .filter(|(n, _)| !roots.contains(n))
            .map(|(_, unit)| unit),
    );
    // A caller may select an alternate std tree. Its directory and module names
    // identify its exports, but cannot grant the built-in process implementation's authority.
    for (_, source, ast) in &mut inputs {
        if let Some(module) = &ast.std_module {
            let path = module.trim_start_matches("std::").replace("::", "/");
            let file = format!("{path}.tr");
            let directory = format!("{path}/mod.tr");
            ast.bundled_std = BUNDLED.iter().any(|(name, text)| {
                (*name == file || *name == directory) && *text == source.as_str()
            });
        }
    }
    let symbols = bind::symbols(&inputs)?;
    for (_, _, ast) in &mut inputs {
        bind::file(ast, &symbols)?;
    }
    Ok(inputs)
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
        let root = s.0.join("alt");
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
        let ast = parse_source(text).expect("bundled hash.tr parses");
        let units = link(vec![(p, text.to_string(), ast)]).expect("links");
        assert_eq!(units[0].2.std_module.as_deref(), Some("std::hash"));
        assert!(units[0].2.bundled_std);
    }
}
