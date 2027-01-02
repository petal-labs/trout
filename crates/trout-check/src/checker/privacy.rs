//! Member access needs the receiver selected by type checking. Keep permissions
//! separate from runtime layouts, code generation and dynamic dispatch.
use super::*;

#[derive(Clone, Copy)]
struct Access<'a> {
    source: &'a ModuleSource,
    visibility: Visibility,
    span: Span,
}

type Members<'a> = BTreeMap<String, BTreeMap<String, Access<'a>>>;

#[derive(Default)]
pub(super) struct Privacy<'a> {
    files: Vec<Option<&'a ModuleSource>>,
    fields: Members<'a>,
    aliases: BTreeMap<&'a str, &'a str>,
    associated: Members<'a>,
}

impl<'a> Privacy<'a> {
    pub(super) fn concrete<'b>(&'b self, mut name: &'b str) -> &'b str {
        // Bound the walk for erroneous cyclic aliases.
        for _ in 0..self.aliases.len() {
            let Some(target) = self.aliases.get(name) else {
                break;
            };
            name = target;
        }
        name
    }

    pub(super) fn new(files: &'a [SourceFile]) -> Self {
        let mut index = Self {
            files: files.iter().map(|f| f.origin.as_ref()).collect(),
            ..Default::default()
        };
        for file in files {
            let Some(source) = &file.origin else { continue };
            let mut fields = |record: &StructDecl| {
                let table = index.fields.entry(record.name.clone()).or_default();
                for f in &record.fields {
                    table.insert(
                        f.name.clone(),
                        Access {
                            source,
                            visibility: f.visibility,
                            span: f.span,
                        },
                    );
                }
            };
            for item in &file.items {
                match &item.kind {
                    TopItemKind::Struct(s) => fields(s),
                    TopItemKind::TypeAlias(a) => {
                        if let Some(TypeExpr {
                            kind: TypeKind::Named { path, .. },
                            ..
                        }) = &a.target
                        {
                            index.aliases.insert(&a.name, path.last_ident());
                        }
                    }
                    TopItemKind::Spec(s) => {
                        for m in &s.members {
                            if let SpecMemberKind::Struct(s) = &m.kind {
                                fields(s);
                            }
                            if let Some(name) = m.name() {
                                index
                                    .associated
                                    .entry(s.path.owner_key().into_owned())
                                    .or_default()
                                    .insert(
                                        name.into(),
                                        Access {
                                            source,
                                            visibility: item.visibility.min(m.visibility),
                                            span: m.span,
                                        },
                                    );
                            }
                        }
                    }
                    TopItemKind::Impl(i) => {
                        for m in &i.members {
                            let name = match &m.kind {
                                ImplMemberKind::Fn(f) | ImplMemberKind::GhostFn(f) => &f.sig.name,
                                ImplMemberKind::Const(c) => &c.name,
                                _ => continue,
                            };
                            let access = Access {
                                source,
                                visibility: m.visibility,
                                span: m.span,
                            };
                            for owner in std::iter::once(i.path.owner_key()).chain(i.receiver_key())
                            {
                                index
                                    .associated
                                    .entry(owner.into_owned())
                                    .or_default()
                                    .entry(name.clone())
                                    .or_insert(access);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        index
    }
}

impl CallChecker<'_> {
    pub(super) fn check_member_access(
        &mut self,
        owner: &str,
        member: &str,
        field: bool,
        span: Span,
    ) {
        let index = &self.index.privacy;
        let table = if field {
            &index.fields
        } else {
            &index.associated
        };
        let Some(from) = index.files[self.file_idx] else {
            return;
        };
        let owner = index.concrete(owner.strip_prefix("dyn ").unwrap_or(owner));
        let bounds = self
            .generics
            .iter()
            .filter(|g| g.name == owner)
            .flat_map(|g| &g.bounds)
            .map(|p| p.owner_key());
        for owner in std::iter::once(std::borrow::Cow::Borrowed(owner)).chain(bounds) {
            let Some(access) = table.get(owner.as_ref()).and_then(|t| t.get(member)) else {
                continue;
            };
            if !access
                .visibility
                .accessible_from(&access.source.module, &from.module)
                || access.visibility < self.contract_visibility
            {
                self.diagnostics.push(CheckDiagnostic {
                    file: None,
                    code: "E0150",
                    severity: "error",
                    symbol: self.symbol.into(),
                    span,
                    message: format!(
                        "inaccessible member {owner}::{member} at {}:{}..{}; defined at {}:{}..{}",
                        from.file.display(),
                        span.start,
                        span.end,
                        access.source.file.display(),
                        access.span.start,
                        access.span.end
                    ),
                });
            }
        }
    }
}
