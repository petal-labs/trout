use super::*;
use trout_check::identity::IndexContext;
use trout_syntax::{Keyword, Token, TokenKind, lex};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RenameKey {
    Declaration(usize),
    Alias(PathBuf, usize),
}

#[derive(Clone, Debug)]
pub struct Occurrence {
    pub span: Span,
    pub symbol: Option<usize>,
    pub spelling: RenameKey,
    pub definition: bool,
}

fn tokens_at(tokens: &[Token], span: Span) -> &[Token] {
    let start = tokens.partition_point(|t| t.span.end <= span.start);
    let end = tokens.partition_point(|t| t.span.start < span.end);
    &tokens[start.min(end)..end]
}
fn ident(t: &Token) -> Option<&str> {
    match &t.kind {
        TokenKind::Ident(name) => Some(name),
        TokenKind::Kw(Keyword::Scope) => Some("scope"),
        _ => None,
    }
}
struct Binding {
    module: Option<String>,
    key: RenameKey,
    symbol: Option<usize>,
    scope: Span,
}
impl Namespace {
    fn record(
        &mut self,
        file: &Path,
        span: Span,
        symbol: Option<usize>,
        spelling: RenameKey,
        definition: bool,
    ) {
        self.occurrences.entry(file.to_owned()).or_default().insert(
            span.start,
            Occurrence {
                span,
                symbol,
                spelling,
                definition,
            },
        );
    }
    pub(super) fn index_occurrences(&mut self, db: &TroutDb, ctx: &IndexContext) {
        let map = db.resolutions();
        let mut declarations = BTreeMap::<PathBuf, Vec<_>>::new();
        for (n, d) in self.symbols.iter().enumerate() {
            for loc in d.signature.iter().chain(&d.definition) {
                declarations
                    .entry(loc.file.to_path_buf())
                    .or_default()
                    .push((n, loc.span));
            }
        }
        // An explicit public alias owns its spelling, even when it equals the original name.
        let mut public = BTreeMap::new();
        let mut forwarded = BTreeMap::new();
        for (file, _, ast) in db.parsed_entries() {
            let file = Path::new(file);
            let Some(owner) = map.module(file) else {
                continue;
            };
            for i in ast.imports.iter().filter(|i| i.reexport) {
                let alias = i.alias.as_deref().unwrap_or(i.path.last_ident());
                let path = format!("{owner}::{alias}");
                if i.alias.is_some() {
                    public.insert(path, RenameKey::Alias(file.into(), i.span.start));
                } else {
                    forwarded.insert(
                        path,
                        self.expand_module(&self.absolute(owner, &i.path.owner_key())),
                    );
                }
            }
        }
        let source_key = |path: String, n: usize| {
            let mut p = &path;
            let mut seen = BTreeSet::new();
            while let Some(next) = forwarded.get(p) {
                if !seen.insert(p) {
                    break;
                }
                p = next;
            }
            public.get(p).cloned().unwrap_or(RenameKey::Declaration(n))
        };
        for (file, src, ast) in db.parsed_entries() {
            let file = Path::new(file);
            let Some(owner) = map.module(file) else {
                continue;
            };
            let Ok(tokens) = lex(src) else { continue };
            for (n, span) in declarations.remove(file).unwrap_or_default() {
                let symbol = &self.symbols[n];
                let leaf = symbol.id.name.name.rsplit("::").next().unwrap();
                let fragment = tokens_at(&tokens, span);
                let start = fragment
                    .iter()
                    .position(|t| {
                        matches!(
                            t.kind,
                            TokenKind::Kw(
                                Keyword::Fn
                                    | Keyword::Spec
                                    | Keyword::Struct
                                    | Keyword::Enum
                                    | Keyword::Type
                                    | Keyword::Const
                            )
                        )
                    })
                    .unwrap_or(0);
                if let Some(t) = fragment[start..].iter().find(|t| ident(t) == Some(leaf)) {
                    self.record(file, t.span, Some(n), RenameKey::Declaration(n), true);
                }
            }
            let mut bindings = BTreeMap::<String, Vec<Binding>>::new();
            let global = Span::new(0, src.len());
            let imports = ast.imports.iter().map(|i| (i, global)).chain(
                ast.items
                    .iter()
                    .flat_map(|item| item.kind.scoped_imports().map(move |i| (i, item.span))),
            );
            for (i, scope) in imports {
                let name = i.alias.as_deref().unwrap_or(i.path.last_ident());
                let target = map
                    .imports()
                    .get(file)
                    .and_then(|s| s.get(name))
                    .and_then(|targets| targets.iter().find(|t| t.use_span == i.span));
                let id = target.and_then(|t| t.declaration_id(ctx)).or_else(|| {
                    map.reference(file, i.path.span)
                        .and_then(|r| r.declaration.declaration_id(ctx))
                });
                let n = id.and_then(|id| self.by_id.get(&id).copied());
                let fragment = tokens_at(&tokens, i.span);
                let before = fragment
                    .iter()
                    .position(|t| t.kind == TokenKind::Kw(Keyword::As))
                    .unwrap_or(fragment.len());
                let original = n.map(|n| {
                    source_key(
                        self.expand_module(&self.absolute(owner, &i.path.owner_key())),
                        n,
                    )
                });
                if let Some(key) = &original
                    && let Some(t) = fragment[..before].iter().rev().find(|t| ident(t).is_some())
                {
                    self.record(file, t.span, n, key.clone(), false);
                }
                let key = if i.alias.is_some() {
                    let key = RenameKey::Alias(file.into(), i.span.start);
                    if let Some(t) = fragment.get(before + 1) {
                        self.record(file, t.span, n, key.clone(), true);
                    }
                    key
                } else if let Some(key) = original {
                    key
                } else {
                    continue;
                };
                bindings.entry(name.into()).or_default().push(Binding {
                    module: target
                        .filter(|t| t.declaration.is_none())
                        .map(|t| t.module.clone())
                        .or_else(|| {
                            i.resolved
                                .as_ref()
                                .filter(|r| r.member.is_none())
                                .map(|r| r.module.clone())
                        }),
                    key,
                    symbol: n,
                    scope,
                });
            }
            for (span, r) in map.references(file) {
                let Some(n) = r
                    .declaration
                    .declaration_id(ctx)
                    .and_then(|id| self.by_id.get(&id).copied())
                else {
                    continue;
                };
                let parts: Vec<_> = tokens_at(&tokens, span)
                    .iter()
                    .filter_map(|t| Some((ident(t)?, t.span)))
                    .collect();
                let Some(end) = parts.len().checked_sub(r.remaining_segments + 1) else {
                    continue;
                };
                if let Some((owner, member)) = r.member_location()
                    && let Some(&member_id) = self
                        .source_ids
                        .get(owner)
                        .and_then(|ids| ids.get(&member.start))
                    && let Some((_, sp)) = parts.get(end + 1)
                {
                    self.record(
                        file,
                        *sp,
                        Some(member_id),
                        RenameKey::Declaration(member_id),
                        false,
                    );
                }
                let (leaf, token) = parts[end];
                // Imports and declarations have already been recorded with precise binding roles.
                if self.at(file, token.start).is_some() {
                    continue;
                }
                let head = parts[0].0;
                let binding = bindings.get(head).and_then(|list| {
                    list.iter()
                        .filter(|b| {
                            b.scope.start <= span.start
                                && span.end <= b.scope.end
                                && (if end == 0 {
                                    b.symbol == Some(n)
                                } else {
                                    b.symbol.is_none()
                                })
                        })
                        .min_by_key(|b| b.scope.end - b.scope.start)
                });
                let key = if let Some(b) = binding {
                    if end == 0 {
                        b.key.clone()
                    } else {
                        self.record(file, parts[0].1, None, b.key.clone(), false);
                        let suffix = parts[1..=end]
                            .iter()
                            .map(|p| p.0)
                            .collect::<Vec<_>>()
                            .join("::");
                        source_key(
                            self.expand_module(&format!(
                                "{}::{suffix}",
                                b.module.as_deref().unwrap_or(head)
                            )),
                            n,
                        )
                    }
                } else {
                    let path = parts[..=end]
                        .iter()
                        .map(|p| p.0)
                        .collect::<Vec<_>>()
                        .join("::");
                    source_key(self.expand_module(&self.absolute(owner, &path)), n)
                };
                if leaf == r.declaration.name || key != RenameKey::Declaration(n) {
                    self.record(file, token, Some(n), key, false);
                }
            }
        }
    }
    pub fn at(&self, file: &Path, offset: usize) -> Option<&Occurrence> {
        self.occurrences
            .get(file)?
            .range(..=offset)
            .next_back()
            .map(|(_, o)| o)
            .filter(|o| offset < o.span.end)
    }
    pub fn occurrences(&self) -> impl Iterator<Item = (&Path, &Occurrence)> {
        self.occurrences
            .iter()
            .flat_map(|(file, spans)| spans.values().map(move |o| (file.as_path(), o)))
    }
}
