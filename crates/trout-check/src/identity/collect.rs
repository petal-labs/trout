use super::*;
use std::collections::hash_map::Entry;
use trout_syntax::ast::{self, *};

struct Collector<'a> {
    handle: ModuleHandle,
    index: &'a mut DeclarationIndex,
    module: Arc<ModuleId>,
    path: Arc<std::path::Path>,
    imports: BTreeMap<&'a str, &'a ast::Path>,
    root: &'a PackageRoot,
    context: &'a IndexContext,
    bindings: Option<&'a crate::imports::FileImports>,
}

pub(super) fn file(
    index: &mut DeclarationIndex,
    module: Arc<ModuleId>,
    path: &std::path::Path,
    ast: &SourceFile,
    root: &PackageRoot,
    context: &IndexContext,
    bindings: Option<&crate::imports::FileImports>,
) {
    let path: Arc<std::path::Path> = path.into();
    let handle = *index
        .module_handles
        .entry(module.clone())
        .or_insert_with(|| {
            let h = ModuleHandle(u32::try_from(index.modules.len()).expect("too many modules"));
            index.modules.push(Module::default());
            h
        });
    let paths = &mut index.modules[handle.0 as usize].files;
    for previous in paths.iter() {
        if implementation_path(previous) != implementation_path(&path) {
            index.conflicts.push(Conflict {
                name: module.segments.join("::"),
                first: Location {
                    file: previous.clone(),
                    span: Span::default(),
                },
                second: Location {
                    file: path.clone(),
                    span: Span::default(),
                },
            });
        }
    }
    paths.push(path.clone());
    let imports = ast
        .imports
        .iter()
        .map(|i| (i.alias.as_deref().unwrap_or(i.path.last_ident()), &i.path))
        .collect();
    let mut collect = Collector {
        handle,
        index,
        module,
        path,
        imports,
        root,
        context,
        bindings,
    };
    for item in &ast.items {
        collect.item(item);
    }
}

impl Collector<'_> {
    fn insert(
        &mut self,
        owner: &[String],
        name: &str,
        kind: Kind,
        span: Span,
        signature: bool,
        attrs: &[Attr],
    ) {
        let scopes = &mut self.index.modules[self.handle.0 as usize].scopes;
        if !scopes.contains_key(owner) {
            scopes.insert(owner.into(), Names::default());
        }
        let names = scopes.get_mut(owner).expect("scope inserted");
        let table = match kind.space() {
            Space::Type => &mut names.types,
            Space::Value => &mut names.values,
        };
        let loc = Location {
            file: self.path.clone(),
            span,
        };
        let record = match table.entry(name.into()) {
            Entry::Occupied(e) => &mut self.index.records[e.get().0 as usize],
            Entry::Vacant(e) => {
                let handle =
                    Handle(u32::try_from(self.index.records.len()).expect("too many declarations"));
                let id = DeclarationId {
                    name: DeclarationName {
                        module: self.module.clone(),
                        owner: owner.into(),
                        space: kind.space(),
                        name: e.key().clone(),
                    },
                    kind,
                };
                e.insert(handle);
                self.index.records.push(Declaration {
                    id,
                    module: self.handle,
                    signature: None,
                    definition: None,
                    is_test: false,
                    is_sim_test: false,
                    ambiguous: false,
                });
                &mut self.index.records[handle.0 as usize]
            }
        };
        let previous = if record.id.kind != kind {
            record.definition.as_ref().or(record.signature.as_ref())
        } else if signature {
            record.signature.as_ref()
        } else {
            record.definition.as_ref()
        };
        if let Some(first) = previous {
            record.ambiguous = true;
            self.index.conflicts.push(Conflict {
                name: name.into(),
                first: first.clone(),
                second: loc,
            });
        } else {
            if signature {
                record.signature = Some(loc);
            } else {
                record.definition = Some(loc);
            }
            record.is_test |= attrs.iter().any(|a| a.name == "test");
            record.is_sim_test |= attrs.iter().any(|a| a.name == "sim_test");
        }
    }

    // Expand the qualifier of an associated declaration before constructing its key.
    // The package slot is independent of the manifest alias used to reach it.
    fn qualified(&self, path: &[&str], local: bool) -> Vec<String> {
        if !local
            && let Some(binding) =
                self.bindings
                    .and_then(|b| b.get(path[0]))
                    .and_then(|candidates| {
                        candidates.iter().find(|b| {
                            b.declaration
                                .as_ref()
                                .is_none_or(|d| d.kind.space() == Space::Type)
                        })
                    })
            && let Some(module) = self.context.import_module(&binding.module)
        {
            let components = module
                .segments
                .iter()
                .map(String::as_str)
                .chain(binding.declaration.iter().map(|d| d.name.as_str()))
                .chain(path[1..].iter().copied());
            return owner_path(&module.package, components);
        }
        let mut names = path.to_vec();
        let import = self.imports.get(names[0]).filter(|_| !local);
        if let Some(path) = import {
            names.splice(0..1, path.segments.iter().map(|s| s.name.as_str()));
        }
        let mut package = &self.module.package;
        let mut prefix = &[][..];
        if !local && names[0] == "std" {
            package = toolchain_package();
            names.remove(0);
        } else if !local
            && self.module.package.source != "toolchain"
            && let Some(root) = self
                .root
                .deps
                .get(names[0])
                .and_then(|n| self.context.roots.get(n))
        {
            package = &root.package;
            names.remove(0);
        } else if local || (import.is_none() && names.len() == 1) {
            prefix = &self.module.segments;
        }
        owner_path(package, prefix.iter().map(String::as_str).chain(names))
    }

    fn assoc(&self, path: &ast::Path, declaration: bool) -> Vec<String> {
        let names: Vec<_> = path.segments.iter().map(|s| s.name.as_str()).collect();
        self.qualified(
            &names,
            declaration || path.segments.iter().any(|s| s.sep == PathSep::Dot),
        )
    }

    fn type_tokens(&self, ty: &TypeExpr, generics: &[GenericParam]) -> Vec<String> {
        use trout_syntax::{TokenKind, lex};
        // Format before tokenizing: comments, spans and source whitespace do not identify a type.
        let text = trout_syntax::fmt::format_type(ty);
        let tokens = lex(&text).expect("formatter emits valid type syntax");
        let mut out = Vec::new();
        let mut i = 0;
        while i + 1 < tokens.len() {
            if let TokenKind::Ident(head) = &tokens[i].kind {
                let mut path = vec![head.as_str()];
                while matches!(tokens[i + 1].kind, TokenKind::ColonColon)
                    && let TokenKind::Ident(next) = &tokens[i + 2].kind
                {
                    path.push(next);
                    i += 2;
                }
                if let Some(index) = generics.iter().position(|g| &g.name == head) {
                    out.push(format!("@param{index}"));
                    out.extend(path.into_iter().skip(1).map(str::to_owned));
                } else if trout_syntax::is_primitive_type(head)
                    || matches!(
                        i.checked_sub(1).map(|n| &tokens[n].kind),
                        Some(TokenKind::At | TokenKind::Dot)
                    )
                {
                    out.extend(path.into_iter().map(str::to_owned));
                } else {
                    out.extend(self.qualified(&path, false));
                }
            } else {
                out.push(text[tokens[i].span.start..tokens[i].span.end].into());
            }
            i += 1;
        }
        out
    }

    fn enumeration(&mut self, owner: &[String], e: &EnumDecl, span: Span) {
        self.insert(owner, &e.name, Kind::Enum, span, false, &[]);
        let mut variants = owner.to_vec();
        variants.extend(["@enum".into(), e.name.clone()]);
        for v in &e.variants {
            self.insert(&variants, &v.name, Kind::Variant, v.span, false, &[]);
        }
    }

    fn item(&mut self, item: &TopItem) {
        let span = item.span;
        match &item.kind {
            TopItemKind::Fn(f) => {
                self.insert(&[], &f.sig.name, Kind::Function, span, false, &item.attrs)
            }
            TopItemKind::GhostFn(f) => {
                self.insert(&[], &f.sig.name, Kind::Ghost, span, false, &item.attrs)
            }
            TopItemKind::Struct(s) => self.insert(&[], &s.name, Kind::Struct, span, false, &[]),
            TopItemKind::Enum(e) => self.enumeration(&[], e, span),
            TopItemKind::Const(c) => self.insert(&[], &c.name, Kind::Constant, span, false, &[]),
            TopItemKind::TypeAlias(a) => self.insert(&[], &a.name, Kind::Alias, span, false, &[]),
            TopItemKind::ExternBlock(b) => {
                for f in &b.fns {
                    self.insert(&[], &f.name, Kind::Extern, f.span, false, &[]);
                }
            }
            TopItemKind::Spec(s) => {
                self.insert(
                    &[],
                    &s.path.display_str().replace('.', "::"),
                    Kind::Spec,
                    span,
                    false,
                    &[],
                );
                let mut owner = self.assoc(&s.path, true);
                for (i, generic) in s.generics.iter().enumerate() {
                    owner.push(if generic.is_effect { "@effect" } else { "@arg" }.into());
                    owner.push(format!("@param{i}"));
                }
                for member in &s.members {
                    let (name, kind, signature) = match &member.kind {
                        SpecMemberKind::Import(_) => continue,
                        SpecMemberKind::FnSig(f) => (&f.name, Kind::Function, true),
                        SpecMemberKind::GhostFn(f) => (&f.sig.name, Kind::Ghost, false),
                        SpecMemberKind::Const(c) => (&c.name, Kind::Constant, false),
                        SpecMemberKind::Struct(s) => (&s.name, Kind::Struct, false),
                        SpecMemberKind::TypeAlias(a) => (&a.name, Kind::Alias, false),
                        SpecMemberKind::Enum(e) => {
                            self.enumeration(&owner, e, member.span);
                            continue;
                        }
                    };
                    self.insert(&owner, name, kind, member.span, signature, &member.attrs);
                }
            }
            TopItemKind::Impl(imp) => {
                let mut owner = self.assoc(&imp.path, false);
                for arg in &imp.path_args {
                    match arg {
                        TypeArg::Type(ty) => {
                            owner.push("@arg".into());
                            owner.extend(self.type_tokens(ty, &imp.generics));
                        }
                        TypeArg::Effect(e) => {
                            let param = imp
                                .generics
                                .iter()
                                .position(|g| g.is_effect && g.name == e.name);
                            owner.push("@effect".into());
                            owner.push(
                                param.map_or_else(|| e.name.clone(), |i| format!("@param{i}")),
                            );
                            owner.extend(e.arg.iter().cloned());
                        }
                    }
                }
                if let Some(ty) = &imp.for_type {
                    owner.push("@for".into());
                    owner.extend(self.type_tokens(ty, &imp.generics));
                }
                for member in &imp.members {
                    let (name, kind) = match &member.kind {
                        ImplMemberKind::Import(_) => continue,
                        ImplMemberKind::Fn(f) => (&f.sig.name, Kind::Function),
                        ImplMemberKind::GhostFn(f) => (&f.sig.name, Kind::Ghost),
                        ImplMemberKind::Const(c) => (&c.name, Kind::Constant),
                    };
                    self.insert(&owner, name, kind, member.span, false, &member.attrs);
                }
            }
        }
    }
}

fn owner_path<'a>(package: &PackageId, parts: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut names = vec![
        "@path".into(),
        package.source.clone(),
        package.locator.clone(),
        package.name.clone(),
        package.version.clone(),
    ];
    names.extend(parts.into_iter().map(str::to_owned));
    names.push("@end".into());
    names
}
