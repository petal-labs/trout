//! Public paths are bindings. Lowering and verification only receive the original owner.
use super::*;
use std::borrow::Cow;

#[derive(Clone, Debug)]
pub struct PublicExport {
    /// File containing the public binding. Its span is `target.use_span`.
    pub file: Arc<Path>,
    /// Final module or declaration, independent of intermediate facades.
    pub target: ImportTarget,
    /// Checker symbol for projecting a function's signature onto its public path.
    pub linked_name: Option<String>,
}

impl Symbols {
    /// Follow module prefixes as well as item aliases. During construction a missing
    /// dependency suspends this lookup until its own path has been resolved.
    pub(super) fn expand_exports<'a>(
        &self,
        full: &'a str,
        pending: impl Fn(&str) -> bool,
    ) -> Result<Cow<'a, str>, String> {
        let mut segments = full.split("::");
        let mut path = segments.next().unwrap_or_default().to_owned();
        let mut changed = false;
        for segment in segments {
            path.push_str("::");
            path.push_str(segment);
            changed |= self.expand_binding(&mut path, &pending)?;
        }
        Ok(if changed {
            Cow::Owned(path)
        } else {
            Cow::Borrowed(full)
        })
    }

    fn expand_binding(
        &self,
        path: &mut String,
        pending: impl Fn(&str) -> bool,
    ) -> Result<bool, String> {
        if let Some(export) = self.exports.get(path) {
            path.clone_from(&export.target.module);
            if let Some(d) = &export.target.declaration {
                path.push_str("::");
                path.push_str(&d.name);
            }
            Ok(true)
        } else if pending(path) {
            Err(path.clone())
        } else {
            Ok(false)
        }
    }

    /// Cache only fully resolved prefixes. An unfinished dependency must still
    /// suspend the current DFS frame so cycles have the same path as single imports.
    fn expand_export_group(
        &self,
        source: &str,
        prefixes: &mut BTreeMap<String, String>,
        pending: impl Fn(&str) -> bool,
    ) -> Result<String, String> {
        let (prefix, leaf) = source.rsplit_once("::").expect("group member has a prefix");
        if !prefixes.contains_key(prefix) {
            let owner = self.expand_exports(prefix, &pending)?.into_owned();
            prefixes.insert(prefix.to_owned(), owner);
        }
        let mut target = format!("{}::{leaf}", prefixes[prefix]);
        self.expand_binding(&mut target, pending)?;
        Ok(target)
    }

    pub(super) fn collect_exports(&mut self, units: &[BoundUnit]) -> Result<(), ManifestError> {
        struct Site<'a> {
            unit: &'a BoundUnit,
            import: &'a Import,
            source: String,
        }
        let mut pending = BTreeMap::<String, Site>::new();
        let mut order = Vec::new();
        for unit in units {
            let mut group_prefix = None;
            for import in unit.ast.imports.iter().filter(|i| i.reexport) {
                let name = import.alias.as_deref().unwrap_or(import.path.last_ident());
                let path = format!("{}::{name}", unit.module_key);
                let source = if let Some(group) = &import.group {
                    self.group_path(unit, import, group, &mut group_prefix, false)?
                } else {
                    self.absolute_import(unit, &import.path, import.span)?
                };
                if !unit.module_key.contains("::")
                    && let Some(dep) = unit.dep_aliases.get(name)
                    && dep != &source
                {
                    return Err(error(format!(
                        "public name {path} at {}:{}..{} conflicts with dependency alias {name} for {dep}",
                        unit.path.display(),
                        import.span.start,
                        import.span.end
                    )));
                }
                let conflict = |file: &Path, span: Span| {
                    error(format!(
                        "competing public name {path} at {}:{}..{} and {}:{}..{}",
                        unit.path.display(),
                        import.span.start,
                        import.span.end,
                        file.display(),
                        span.start,
                        span.end
                    ))
                };
                if let Some(other) = pending.get(&path) {
                    return Err(conflict(&other.unit.path, other.import.span));
                }
                if let Some(d) = self.modules[&unit.module_key]
                    .names
                    .get(name)
                    .and_then(|ds| ds.first())
                {
                    return Err(conflict(&d.file, d.span));
                }
                if let Some(module) = self.modules.get(&path)
                    && path != source
                {
                    return Err(conflict(&module.file, Span::default()));
                }
                order.push(path.clone());
                pending.insert(
                    path,
                    Site {
                        unit,
                        import,
                        source,
                    },
                );
            }
        }
        let mut prefixes = BTreeMap::new();
        for root in order {
            if !pending.contains_key(&root) {
                continue;
            }
            let mut stack = vec![root.clone()];
            let mut active = BTreeSet::from([root]);
            while let Some(path) = stack.last() {
                let site = &pending[path];
                let span = site.import.span;
                let location =
                    || format!("{}:{}..{}", site.unit.path.display(), span.start, span.end);
                // A physical module may be publicly bound under its existing name.
                let identity = path == &site.source && self.modules.contains_key(path);
                let unresolved = |p: &str| (!identity || p != path) && pending.contains_key(p);
                let expanded = if site.import.group.is_some() {
                    self.expand_export_group(&site.source, &mut prefixes, unresolved)
                        .map(Cow::Owned)
                } else {
                    self.expand_exports(&site.source, unresolved)
                };
                let full = match expanded {
                    Ok(full) => full,
                    Err(next) if active.insert(next.clone()) => {
                        stack.push(next);
                        continue;
                    }
                    Err(next) => {
                        let chain = stack
                            .iter()
                            .skip_while(|p| **p != next)
                            .chain([&next])
                            .map(|p| {
                                let s = &pending[p];
                                format!(
                                    "{p} at {}:{}..{}",
                                    s.unit.path.display(),
                                    s.import.span.start,
                                    s.import.span.end
                                )
                            })
                            .collect::<Vec<_>>();
                        return Err(ManifestError {
                            code: "E0151",
                            message: format!("cyclic public export: {}", chain.join(" -> ")),
                        });
                    }
                };
                let target = self
                    .lookup(&site.unit.module_key, &full, span)
                    .map_err(|e| error(format!("{} (pub use at {})", e.message, location())))?;
                if let Some(d) = &target.declaration
                    && !d.visibility.is_public()
                {
                    return Err(error(format!(
                        "public export {path} at {} widens restricted {}::{} defined at {}:{}..{}",
                        location(),
                        d.module,
                        d.name,
                        d.file.display(),
                        d.span.start,
                        d.span.end
                    )));
                }
                let linked_name = target
                    .declaration
                    .as_ref()
                    .filter(|d| d.kind == Kind::Function)
                    .map(|d| self.linked(&d.module, &d.name, d.kind.space()));
                self.exports.insert(
                    path.clone(),
                    PublicExport {
                        file: site.unit.path.clone().into(),
                        target,
                        linked_name,
                    },
                );
                pending.remove(path);
                active.remove(path);
                stack.pop();
            }
        }
        Ok(())
    }
}

impl ResolutionMap {
    /// Add display paths to the public API without creating executable or proof declarations.
    pub fn extend_public_surface(&self, surface: &mut Vec<crate::SurfaceFn>) {
        if self.exports.is_empty() || surface.is_empty() {
            return;
        }
        let signatures: BTreeMap<_, _> = surface
            .iter()
            .map(|s| (s.qualified_name.as_str(), s))
            .collect();
        let aliases: Vec<_> = self
            .exports
            .iter()
            .filter_map(|(path, export)| {
                let symbol = export.linked_name.as_deref()?;
                let mut alias = (*signatures.get(symbol)?).clone();
                alias.signature_summary = alias.signature_summary.replacen(
                    &format!("fn {symbol}"),
                    &format!("fn {path}"),
                    1,
                );
                alias.qualified_name.clone_from(path);
                Some(alias)
            })
            .collect();
        surface.extend(aliases);
    }
}
