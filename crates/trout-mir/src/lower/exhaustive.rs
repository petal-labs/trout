//! Finds a value that no `match` arm covers.
use super::*;

/// A pattern for one value. `None` matches anything.
type Column<'p> = Option<&'p Pattern>;

fn column(p: &Pattern) -> Column<'_> {
    match p {
        Pattern::Wildcard(_) | Pattern::Ident(..) | Pattern::MutIdent(..) => None,
        _ => Some(p),
    }
}

impl WorkspaceIndex {
    /// A pattern for values of type `ty` that reach none of `arms`, as source would spell it.
    pub(super) fn uncovered(
        &self,
        arms: &[MatchArm],
        ty: &ResolvedTy,
    ) -> Result<Option<String>, LowerError> {
        let rows = arms.iter().map(|arm| vec![column(&arm.pattern)]).collect();
        Ok(self
            .uncovered_row(rows, std::slice::from_ref(ty))?
            .map(|mut row| row.remove(0)))
    }

    /// Each row holds one arm's patterns for the values of `types`.
    fn uncovered_row(
        &self,
        rows: Vec<Vec<Column<'_>>>,
        types: &[ResolvedTy],
    ) -> Result<Option<Vec<String>>, LowerError> {
        let Some((ty, rest)) = types.split_first() else {
            return Ok(rows.is_empty().then(Vec::new));
        };
        // Each constructor of `ty`: its name and the types inside it.
        let constructors: Vec<(String, Vec<ResolvedTy>)> = match ty {
            _ if rows.iter().all(|row| row[0].is_none()) => Vec::new(),
            ResolvedTy::Enum { name, type_args } => self
                .enum_variants(name, type_args)?
                .into_iter()
                .map(|(_, variant, fields)| (variant, fields))
                .collect(),
            ResolvedTy::Int(IntKind::Bool) => {
                vec![("true".into(), Vec::new()), ("false".into(), Vec::new())]
            }
            ResolvedTy::Tuple(items) => vec![(String::new(), items.clone())],
            _ => Vec::new(),
        };
        if constructors.is_empty() {
            // Literals never cover every value, so only rows that match anything count.
            let rows = rows
                .iter()
                .filter(|row| row[0].is_none())
                .map(|row| row[1..].to_vec())
                .collect();
            let missing = self.uncovered_row(rows, rest)?;
            return Ok(missing.map(|mut row| {
                row.insert(0, "_".into());
                row
            }));
        }
        for (name, fields) in constructors {
            let inner = rows
                .iter()
                .filter_map(|row| {
                    let args = match row[0] {
                        None => &[][..],
                        Some(Pattern::Variant { path, args, .. }) if path.last_ident() == name => {
                            args.as_slice()
                        }
                        Some(Pattern::BoolLit(b, _)) if b.to_string() == name => &[],
                        Some(Pattern::Tuple(items, _)) => items.as_slice(),
                        Some(_) => return None,
                    };
                    let given = args.iter().map(column).chain(std::iter::repeat(None));
                    let given = given.take(fields.len());
                    Some(given.chain(row[1..].iter().copied()).collect())
                })
                .collect();
            let types: Vec<_> = fields.iter().chain(rest).cloned().collect();
            if let Some(mut row) = self.uncovered_row(inner, &types)? {
                let tail = row.split_off(fields.len());
                let shown = source_name(&name);
                let value = match (name.is_empty(), row.is_empty()) {
                    (false, true) => shown,
                    _ => format!("{shown}({})", row.join(", ")),
                };
                return Ok(Some(std::iter::once(value).chain(tail).collect()));
            }
        }
        Ok(None)
    }
}
