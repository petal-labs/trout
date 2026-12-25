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
fn physical_name(path: &Path, root: Option<&Path>) -> Option<String> {
    let path = path.canonicalize().ok()?;
    let dev = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../std");
    let dir = root.unwrap_or(&dev).canonicalize().ok()?;
    let rel = path.strip_prefix(dir).ok()?.with_extension("");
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
    for (path, _, ast) in &mut inputs {
        if ast.std_module.is_none() {
            ast.std_module = physical_name(path, library.root.as_deref());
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
