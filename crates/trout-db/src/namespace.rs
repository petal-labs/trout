//! Source-level view of one resolved project. Public spellings point to the same
//! declaration record, including when multiple facades select one declaration.
mod navigation;
mod query;
use crate::TroutDb;
pub use navigation::{Occurrence, RenameKey};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};
use trout_check::identity::{DeclarationId, Location};
use trout_syntax::{Span, ast::*};

#[derive(Debug)]
pub struct Symbol {
    pub id: DeclarationId,
    pub owner: String,
    pub canonical: String,
    pub visibility: Visibility,
    pub signature: Option<Location>,
    pub definition: Option<Location>,
    pub detail: String,
    pub linked_function: Option<String>,
    effects: Vec<String>,
    contracts: Vec<(String, Span, Vec<DeclarationId>)>,
    implementations: Vec<Location>,
}

impl Symbol {
    pub fn location(&self) -> &Location {
        self.definition
            .as_ref()
            .or(self.signature.as_ref())
            .expect("indexed declaration")
    }
}
#[derive(Default, Debug)]
pub struct Namespace {
    pub symbols: Vec<Symbol>,
    paths: BTreeMap<String, Vec<usize>>,
    modules: BTreeSet<String>,
    module_aliases: BTreeMap<String, String>,
    by_id: BTreeMap<DeclarationId, usize>,
    source_ids: BTreeMap<PathBuf, BTreeMap<usize, usize>>,
    occurrences: BTreeMap<PathBuf, BTreeMap<usize, Occurrence>>,
    dependencies: BTreeMap<String, BTreeMap<String, String>>,
}

struct Meta<'a> {
    visibility: Visibility,
    sig: Option<&'a FnSig>,
    contracts: &'a [ContractClause],
}
fn metadata<'a>(file: &'a SourceFile) -> BTreeMap<usize, Meta<'a>> {
    let mut out = BTreeMap::new();
    let mut put = |span: Span, visibility, sig: Option<&'a FnSig>, contracts| {
        out.insert(
            span.start,
            Meta {
                visibility,
                sig,
                contracts,
            },
        );
    };
    for i in &file.items {
        match &i.kind {
            TopItemKind::Fn(f) | TopItemKind::GhostFn(f) => {
                put(i.span, i.visibility, Some(&f.sig), &f.sig.contracts[..])
            }
            TopItemKind::Struct(s) => put(i.span, i.visibility, None, &s.invariants[..]),
            TopItemKind::Impl(d) => {
                for m in &d.members {
                    let sig = match &m.kind {
                        ImplMemberKind::Fn(f) | ImplMemberKind::GhostFn(f) => Some(&f.sig),
                        _ => None,
                    };
                    put(
                        m.span,
                        m.visibility,
                        sig,
                        sig.map_or(&[][..], |s| &s.contracts),
                    );
                }
            }
            TopItemKind::Spec(d) => {
                put(i.span, i.visibility, None, &[]);
                for m in &d.members {
                    let sig = match &m.kind {
                        SpecMemberKind::FnSig(s) => Some(s),
                        SpecMemberKind::GhostFn(f) => Some(&f.sig),
                        _ => None,
                    };
                    put(
                        m.span,
                        i.visibility.min(m.visibility),
                        sig,
                        sig.map_or(&[][..], |s| &s.contracts),
                    );
                }
            }
            TopItemKind::Enum(d) => {
                put(i.span, i.visibility, None, &[]);
                for v in &d.variants {
                    put(v.span, i.visibility, None, &[]);
                }
            }
            TopItemKind::ExternBlock(d) => {
                for f in &d.fns {
                    put(
                        f.span,
                        d.visibility
                            .get(&f.span.start)
                            .copied()
                            .unwrap_or(i.visibility),
                        Some(f),
                        &f.contracts,
                    );
                }
            }
            _ => put(i.span, i.visibility, None, &[]),
        }
    }
    out
}

impl Namespace {
    pub(super) fn build(db: &TroutDb) -> Result<Self, String> {
        let mut result = Self::default();
        let Some(source) = &db.index_source else {
            return Ok(result);
        };
        let ctx = source.context()?;
        let index = db.declaration_index()?;
        let map = db.resolutions();
        let mut by_file = BTreeMap::new();
        for d in index.declarations() {
            let loc = d
                .signature
                .as_ref()
                .or(d.definition.as_ref())
                .expect("indexed declaration");
            by_file
                .entry(loc.file.as_ref())
                .or_insert_with(Vec::new)
                .push((d, loc));
        }
        for (file, text, ast) in db.parsed_entries() {
            let file = Path::new(file);
            let Some(owner) = map.module(file) else {
                continue;
            };
            result.add_module(owner);
            let meta = metadata(ast);
            for (d, loc) in by_file.remove(file).unwrap_or_default() {
                let name = &d.id.name;
                let mut canonical = owner.to_string();
                let scope = name.owner.as_ref();
                let chain = scope
                    .iter()
                    .position(|s| s == "@for")
                    .map_or(scope, |i| &scope[i + 1..]);
                if let Some(end) = chain.iter().position(|s| s == "@end") {
                    if let Some(associated) = chain.get(5..end).and_then(|p| p.last()) {
                        canonical.push_str("::");
                        canonical.push_str(associated);
                    }
                } else if let [tag, en] = chain
                    && tag == "@enum"
                {
                    canonical.push_str("::");
                    canonical.push_str(en);
                }
                canonical.push_str("::");
                canonical.push_str(&name.name);
                let m = meta.get(&loc.span.start);
                let sig = m.and_then(|m| m.sig);
                let detail = sig
                    .and_then(|s| text.get(s.span.start..s.span.end))
                    .map_or_else(
                        || format!("{:?} {canonical}", d.id.kind),
                        |s| s.trim().to_owned(),
                    );
                let contracts = m
                    .into_iter()
                    .flat_map(|m| m.contracts)
                    .map(|c| {
                        let refs = map
                            .references_in(file, c.span)
                            .filter_map(|r| r.declaration.declaration_id(&ctx))
                            .collect();
                        (
                            text.get(c.span.start..c.span.end).unwrap_or("").to_owned(),
                            c.span,
                            refs,
                        )
                    })
                    .collect();
                let n = result.symbols.len();
                for site in d.signature.iter().chain(&d.definition) {
                    result
                        .source_ids
                        .entry(site.file.to_path_buf())
                        .or_default()
                        .insert(site.span.start, n);
                }
                result.paths.entry(canonical.clone()).or_default().push(n);
                result.by_id.insert(d.id.clone(), n);
                result.symbols.push(Symbol {
                    id: d.id.clone(),
                    owner: owner.into(),
                    canonical,
                    signature: d.signature.clone(),
                    definition: d.definition.clone(),
                    visibility: m.map_or(Visibility::Module, |m| m.visibility),
                    detail,
                    linked_function: sig.map(|s| s.name.clone()),
                    contracts,
                    effects: sig
                        .into_iter()
                        .flat_map(|s| &s.effects)
                        .map(|e| {
                            text.get(e.span.start..e.span.end)
                                .unwrap_or(&e.name)
                                .to_owned()
                        })
                        .collect(),
                    implementations: Vec::new(),
                });
            }
        }
        for (alias, export) in map.exports() {
            if let Some(id) = export.target.declaration_id(&ctx) {
                if let Some(&n) = result.by_id.get(&id) {
                    result.paths.insert(alias.clone(), vec![n]);
                }
            } else {
                result
                    .module_aliases
                    .insert(alias.clone(), export.target.module.clone());
            }
        }
        for (pkg, alias, slot) in map.dependency_aliases() {
            result
                .dependencies
                .entry(pkg.into())
                .or_default()
                .insert(alias.into(), slot.into());
        }
        for (file, _, ast) in db.parsed_entries() {
            let file = Path::new(file);
            for item in &ast.items {
                if let TopItemKind::Impl(imp) = &item.kind {
                    let mut owners = BTreeSet::new();
                    for span in
                        std::iter::once(imp.path.span).chain(imp.for_type.iter().map(|t| t.span))
                    {
                        if let Some(id) = map
                            .reference(file, span)
                            .and_then(|r| r.declaration.declaration_id(&ctx))
                            && let Some(&n) = result.by_id.get(&id)
                        {
                            owners.insert(n);
                        }
                    }
                    if let Some(spec) = map
                        .reference(file, imp.path.span)
                        .and_then(|r| r.declaration.declaration_id(&ctx))
                        .and_then(|id| result.by_id.get(&id).copied())
                    {
                        for m in &imp.members {
                            let Some(&body) = result
                                .source_ids
                                .get(file)
                                .and_then(|ids| ids.get(&m.span.start))
                            else {
                                continue;
                            };
                            let path = format!(
                                "{}::{}",
                                result.symbols[spec].canonical, result.symbols[body].id.name.name
                            );
                            if let Some(ids) = result.paths.get(&path) {
                                for &id in ids {
                                    if id != body && result.symbols[id].signature.is_some() {
                                        result.symbols[id].implementations.push(Location {
                                            file: Arc::from(file),
                                            span: m.span,
                                        });
                                    }
                                }
                            }
                        }
                    }
                    for n in owners {
                        result.symbols[n].implementations.push(Location {
                            file: Arc::from(file),
                            span: item.span,
                        });
                    }
                }
            }
        }
        result.index_occurrences(db, &ctx);
        Ok(result)
    }

    fn add_module(&mut self, mut name: &str) {
        loop {
            self.modules.insert(name.to_owned());
            let Some((parent, _)) = name.rsplit_once("::") else {
                break;
            };
            name = parent;
        }
    }

    fn expand_module(&self, path: &str) -> String {
        let mut prefix = String::new();
        for part in path.split("::") {
            if !prefix.is_empty() {
                prefix.push_str("::");
            }
            prefix.push_str(part);
            if let Some(target) = self.module_aliases.get(&prefix) {
                prefix = target.clone();
            }
        }
        prefix
    }

    fn absolute(&self, owner: &str, path: &str) -> String {
        let pkg = owner.split("::").next().unwrap_or(owner);
        let (head, tail) = path.split_once("::").unwrap_or((path, ""));
        if let Some(slot) = self.dependencies.get(pkg).and_then(|d| d.get(head)) {
            if tail.is_empty() {
                slot.clone()
            } else {
                format!("{slot}::{tail}")
            }
        } else if head == "std" || head == pkg {
            path.to_owned()
        } else {
            format!("{pkg}::{path}")
        }
    }

    pub fn local_completions(&self, db: &TroutDb, file: &Path) -> Vec<(String, String)> {
        let Some(owner) = db.resolutions().module(file) else {
            return vec![];
        };
        let mut items: BTreeMap<_, _> = self.children(owner, Some(owner)).into_iter().collect();
        if let Some(bindings) = db.resolved_imports().get(file) {
            for (name, targets) in bindings {
                if let Some(target) = targets.first() {
                    let detail = target.declaration.as_ref().map_or_else(
                        || format!("module {}", target.module),
                        |d| format!("{}::{}", d.module, d.name),
                    );
                    items.insert(name.clone(), detail);
                }
            }
        }
        items.into_iter().collect()
    }
    pub fn completions(&self, db: &TroutDb, file: &Path, qualifier: &str) -> Vec<(String, String)> {
        let Some(owner) = db.resolutions().module(file) else {
            return vec![];
        };
        let (head, tail) = qualifier.split_once("::").unwrap_or((qualifier, ""));
        let imported = db
            .resolved_imports()
            .get(file)
            .and_then(|s| s.get(head))
            .and_then(|targets| targets.first());
        let prefix = imported.map_or_else(
            || {
                let local = format!("{owner}::{qualifier}");
                if self.paths.contains_key(&local) {
                    local
                } else {
                    self.absolute(owner, qualifier)
                }
            },
            |t| {
                let path = t
                    .declaration
                    .as_ref()
                    .map_or_else(|| t.module.clone(), |d| format!("{}::{}", d.module, d.name));
                if tail.is_empty() {
                    path
                } else {
                    format!("{path}::{tail}")
                }
            },
        );
        self.children(&self.expand_module(&prefix), Some(owner))
    }
    fn children(&self, module: &str, from: Option<&str>) -> Vec<(String, String)> {
        let prefix = format!("{module}::");
        let mut items = BTreeMap::new();
        for (path, ids) in self
            .paths
            .range(prefix.clone()..)
            .take_while(|(p, _)| p.starts_with(&prefix))
        {
            let name = &path[prefix.len()..];
            if !name.contains("::")
                && let Some(s) = ids.iter().map(|n| &self.symbols[*n]).find(|s| {
                    from.map_or(s.visibility.is_public(), |f| {
                        s.visibility.accessible_from(&s.owner, f)
                    })
                })
            {
                items.insert(name.into(), s.detail.clone());
            }
        }
        for p in self
            .modules
            .range(prefix.clone()..)
            .take_while(|p| p.starts_with(&prefix))
            .chain(
                self.module_aliases
                    .range(prefix.clone()..)
                    .take_while(|(p, _)| p.starts_with(&prefix))
                    .map(|(p, _)| p),
            )
        {
            let name = &p[prefix.len()..];
            if !name.contains("::") {
                items.insert(name.into(), format!("module {p}"));
            }
        }
        items.into_iter().collect()
    }
}
