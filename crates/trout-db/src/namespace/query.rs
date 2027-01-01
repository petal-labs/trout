use super::*;
use trout_core::JsonVal::{self, Array, Int, Object, Str};

pub fn id_text(id: &DeclarationId) -> String {
    use std::fmt::Write;
    let mut text = String::new();
    for byte in id.encode() {
        write!(text, "{byte:02x}").unwrap();
    }
    text
}
fn object<const N: usize>(fields: [(&str, JsonVal); N]) -> JsonVal {
    Object(fields.into_iter().map(|(k, v)| (k.into(), v)).collect())
}
fn string(s: &str) -> JsonVal {
    Str(s.into())
}
fn site(path: &Path, span: Span) -> JsonVal {
    object([
        ("file", string(&path.to_string_lossy())),
        ("start", Int(span.start as i128)),
        ("end", Int(span.end as i128)),
    ])
}
fn selector(s: &str) -> bool {
    !s.is_empty()
        && s.split("::").enumerate().all(|(i, p)| {
            if i == 0 && p == "<loose>" {
                return true;
            }
            !p.is_empty()
                && p.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
                && !p.as_bytes()[0].is_ascii_digit()
        })
}
impl Namespace {
    fn symbol_json(&self, n: usize, path: &str) -> JsonVal {
        let s = &self.symbols[n];
        let loc = s.location();
        let pkg = &s.id.name.module.package;
        object([
            ("declaration_id", Str(id_text(&s.id))),
            ("canonical_owner", string(&s.owner)),
            ("canonical_path", string(&s.canonical)),
            ("public_path", string(path)),
            ("kind", Str(format!("{:?}", s.id.kind).to_lowercase())),
            (
                "visibility",
                string(match s.visibility {
                    Visibility::Public => "public",
                    Visibility::Package => "package",
                    Visibility::Module => "module",
                }),
            ),
            (
                "package",
                object([
                    ("name", string(&pkg.name)),
                    ("version", string(&pkg.version)),
                    ("source", string(&pkg.source)),
                    ("locator", string(&pkg.locator)),
                ]),
            ),
            ("definition", site(&loc.file, loc.span)),
            ("signature", string(&s.detail)),
            (
                "effects",
                Array(s.effects.iter().map(|e| string(e)).collect()),
            ),
            (
                "contracts",
                Array(
                    s.contracts
                        .iter()
                        .map(|(text, sp, refs)| {
                            object([
                                ("text", string(text)),
                                ("span", site(&s.signature.as_ref().unwrap_or(loc).file, *sp)),
                                (
                                    "references",
                                    Array(refs.iter().map(|id| Str(id_text(id))).collect()),
                                ),
                            ])
                        })
                        .collect(),
                ),
            ),
        ])
    }
    pub fn select_visible(&self, name: &str, from: Option<&str>) -> Result<Option<usize>, String> {
        if !selector(name) {
            return Err(format!("Q0401: invalid selector `{name}`"));
        }
        let visible = |n: &usize| {
            let s = &self.symbols[*n];
            from.map_or(s.visibility.is_public(), |f| {
                s.visibility.accessible_from(&s.owner, f)
            })
        };
        let mut matches = BTreeSet::new();
        let expanded = self.expand_module(name);
        if let Some(ids) = self.paths.get(&expanded) {
            matches.extend(ids.iter().copied().filter(visible));
        } else if !name.contains("::") || from.is_some() {
            let suffix = format!("::{name}");
            for (path, ids) in &self.paths {
                if path.ends_with(&suffix) {
                    matches.extend(ids.iter().copied().filter(visible));
                }
            }
        }
        if matches.len() > 1 {
            let paths: BTreeSet<_> = matches
                .iter()
                .map(|n| self.symbols[*n].canonical.as_str())
                .collect();
            return Err(format!(
                "Q0402: ambiguous selector `{name}`: {}",
                paths.into_iter().collect::<Vec<_>>().join(", ")
            ));
        }
        Ok(matches.into_iter().next())
    }

    pub fn query(
        &self,
        op: &str,
        module: Option<&str>,
        symbol: Option<&str>,
    ) -> Result<JsonVal, String> {
        let mut rows = Vec::new();
        if let Some(m) = module
            && !selector(m)
        {
            return Err(format!("Q0401: invalid module selector `{m}`"));
        }
        match op {
            "modules" => {
                let expanded = module.map(|m| self.expand_module(m));
                let mut names = BTreeMap::new();
                for (name, canonical) in self
                    .modules
                    .iter()
                    .map(|p| (p, p))
                    .chain(&self.module_aliases)
                {
                    let parent = name.rsplit_once("::").map(|(p, _)| p);
                    if parent == expanded.as_deref() {
                        let public = module.map_or_else(
                            || name.clone(),
                            |m| format!("{m}::{}", name.rsplit("::").next().unwrap()),
                        );
                        names.insert(public, canonical);
                    }
                }
                rows.extend(names.into_iter().map(|(p, c)| {
                    object([("public_path", Str(p)), ("canonical_owner", string(c))])
                }));
            }
            "surface" => {
                let m = module.ok_or("Q0401: filtered surface requires --module")?;
                let prefix = format!("{}::", self.expand_module(m));
                for (p, ids) in self
                    .paths
                    .range(prefix.clone()..)
                    .take_while(|(p, _)| p.starts_with(&prefix))
                {
                    let leaf = &p[prefix.len()..];
                    if !leaf.contains("::") {
                        for &n in ids {
                            if self.symbols[n].visibility.is_public() {
                                rows.push(self.symbol_json(n, &format!("{m}::{leaf}")));
                            }
                        }
                    }
                }
            }
            "declaration" | "references" | "implementations" => {
                let sym = symbol.ok_or("Q0401: missing declaration selector")?;
                if let Some(n) = self.select_visible(sym, None)? {
                    let s = &self.symbols[n];
                    let suffix = format!("::{sym}");
                    let public_path = if sym.contains("::") {
                        sym
                    } else if s.canonical.ends_with(&suffix) {
                        &s.canonical
                    } else {
                        self.paths
                            .iter()
                            .find(|(p, ids)| p.ends_with(&suffix) && ids.contains(&n))
                            .map_or(&s.canonical, |(p, _)| p)
                    };
                    if op == "declaration" {
                        rows.push(self.symbol_json(n, public_path));
                    } else {
                        let locations: Vec<_> = if op == "references" {
                            self.occurrences()
                                .filter(|(_, o)| o.symbol == Some(n) && !o.definition)
                                .map(|(p, o)| site(p, o.span))
                                .collect()
                        } else {
                            s.implementations
                                .iter()
                                .map(|l| site(&l.file, l.span))
                                .chain(
                                    s.definition
                                        .iter()
                                        .filter(|_| s.signature.is_some())
                                        .map(|l| site(&l.file, l.span)),
                                )
                                .collect()
                        };
                        rows.push(object([
                            ("declaration", self.symbol_json(n, public_path)),
                            ("locations", Array(locations)),
                        ]));
                    }
                }
            }
            _ => return Err(format!("Q0401: invalid namespace query `{op}`")),
        }
        Ok(object([
            ("schema_version", Int(1)),
            ("results", Array(rows)),
        ]))
    }
}
