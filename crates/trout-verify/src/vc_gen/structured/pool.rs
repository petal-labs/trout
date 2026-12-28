//! Pool capacity is path-dependent. Each call sees the remaining bytes in the
//! actual pool, and an infallible allocation consumes its layout on that path.
use super::*;
use trout_check::layout_of_slice;

pub(in crate::vc_gen) fn element(items: &[BracketItem]) -> Option<&str> {
    match items {
        [
            BracketItem::Type(TypeExpr {
                kind: TypeKind::Named { path, .. },
                ..
            }),
        ] => Some(path.last_ident()),
        [
            BracketItem::Expr(Expr {
                kind: ExprKind::Ident(name),
                ..
            }),
        ] => Some(name),
        _ => None,
    }
}

pub(super) fn layout(items: &[BracketItem], len: &LinExpr) -> Option<LinExpr> {
    let elem = element(items)?;
    let base = layout_of_slice(elem, 0)?;
    let stride = layout_of_slice(elem, 1)?.checked_sub(base)?;
    len.scale(Rat::from_int(stride.into()))?
        .add(&LinExpr::from_const(base.into()))
}

/// A layout cannot represent a negative length or overflow the byte count.
pub(super) fn valid_layout(
    items: &[BracketItem],
    bytes: &LinExpr,
    max_clauses: usize,
) -> Option<Formula> {
    let base = layout(items, &LinExpr::from_const(0))?;
    dnf_and(
        &le(&base, bytes)?,
        &le(bytes, &LinExpr::from_const(u64::MAX.into()))?,
        max_clauses,
    )
}

impl State {
    pub(super) fn slice_witness(&self, limit: i128) -> Option<(String, i128)> {
        if self.arrays.len() != 1 || !self.facts.is_empty() || limit < 0 {
            return None;
        }
        let key = format!("{}.len", self.arrays.keys().next()?);
        let len = self.env.get(&key)?;
        let var = len.terms.keys().next()?;
        if len != &LinExpr::from_var(var) {
            return None;
        }
        let feasible = self.guards.iter().any(|row| {
            row.iter().all(|a| {
                let mut lhs = a.lhs.clone();
                if let Some(coeff) = lhs.terms.remove(var) {
                    let Some(delta) = coeff.mul(Rat::from_int(limit)) else {
                        return false;
                    };
                    let Some(value) = lhs.constant.add(delta) else {
                        return false;
                    };
                    lhs.constant = value;
                }
                lhs.as_const()
                    .is_some_and(|v| v.is_neg() || (!a.strict && v.is_zero()))
            })
        });
        feasible.then_some((key, limit))
    }

    pub(super) fn concrete_path(&self) -> bool {
        self.guards.iter().any(|row| {
            row.iter().all(|a| {
                a.lhs
                    .as_const()
                    .is_some_and(|v| v.is_neg() || (!a.strict && v.is_zero()))
            })
        })
    }
}

impl Engine<'_> {
    pub(super) fn allocate(
        &mut self,
        s: &mut State,
        pool: &str,
        items: &[BracketItem],
        len: &LinExpr,
        span: Span,
    ) -> Option<()> {
        let max_dnf = self.budget.max_dnf_clauses;
        let available = s.pools.get(pool)?;
        let needed = layout(items, len)?;
        let goal = dnf_and(
            &valid_layout(items, &needed, max_dnf)?,
            &le(&needed, available)?,
            max_dnf,
        )?;
        self.prove(s, &goal, "pool_capacity", span)?;
        let ob = self.obligations.last_mut()?;
        if ob.status.is_proven() {
            ob.code = "V0101";
            ob.kind = "pool_capacity_proven";
        } else if self.model.is_some()
            && s.concrete_path()
            && let Some(n) = len.as_const()
            && n.den == 1
            && (n.num < 0
                || u64::try_from(n.num)
                    .ok()
                    .and_then(|count| layout_of_slice(element(items)?, count))
                    .is_none())
        {
            ob.code = "V0101";
            ob.kind = "pool_capacity_failed";
            ob.message = format!(
                "Slice length {} has no representable allocation layout.",
                n.num
            );
            ob.status = ProofStatus::Refuted {
                counterexample: ValidatedCounterexample {
                    validated: true,
                    inputs: BTreeMap::from([("len".into(), n.num.to_string())]),
                    observed: BTreeMap::from([("layout".into(), "invalid".into())]),
                    expected: BTreeMap::from([(
                        "layout".into(),
                        "representable byte count".into(),
                    )]),
                },
            };
        } else if self.model.is_some()
            && s.concrete_path()
            && let (Some(cap), Some(n)) = (available.as_const(), len.as_const())
            && cap.den == 1
            && n.den == 1
            && let Ok(count) = n.num.try_into()
            && let Some(bytes) = layout_of_slice(element(items)?, count)
            && i128::from(bytes) > cap.num
        {
            ob.code = "V0101";
            ob.kind = "pool_capacity_failed";
            ob.message = format!(
                "Allocation needs {bytes} bytes but pool `{pool}` has {} remaining.",
                cap.num
            );
            ob.status = ProofStatus::Refuted {
                counterexample: ValidatedCounterexample {
                    validated: true,
                    inputs: BTreeMap::from([
                        ("len".into(), n.num.to_string()),
                        (format!("{pool}.remaining"), cap.num.to_string()),
                    ]),
                    observed: BTreeMap::from([("available_bytes".into(), cap.num.to_string())]),
                    expected: BTreeMap::from([("needed_bytes".into(), bytes.to_string())]),
                },
            };
        }
        let remaining = available.sub(&needed)?;
        self.assume_guarded(s, &goal, span)?;
        s.pools.insert(pool.into(), remaining);
        Some(())
    }
}
