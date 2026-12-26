//! A satisfiable relaxation is only a candidate. Replay the original caller
//! from typed inputs, without importing any assumptions about intermediate values.
use super::*;

impl Engine<'_> {
    fn inputs(&self) -> Option<BTreeMap<String, ConcreteVal>> {
        let model = self.model.as_ref()?;
        if self.depth != 0
            || self
                .obligations
                .iter()
                .rev()
                .skip(1)
                .any(|o| !o.status.is_proven())
        {
            return None;
        }
        let mut inputs = BTreeMap::new();
        let mut add = |key: String, kind: &str| {
            let n = model.get(&key).copied().unwrap_or(Rat::ZERO);
            if n.den != 1 {
                return None;
            }
            let input = match kind {
                "bool" if n.num == 0 || n.num == 1 => ConcreteVal::Bool(n.num == 1),
                _ => {
                    let (lo, hi) = integer_limits(kind)?;
                    if !(lo..=hi).contains(&n.num) {
                        return None;
                    }
                    ConcreteVal::Int(n.num)
                }
            };
            inputs.insert(key, input);
            Some(())
        };
        for p in &self.entry.params {
            let Param::Named { name, ty, .. } = p else {
                return None;
            };
            let (key, kind) = match ty {
                ParamType::StackPool => (format!("{name}.remaining"), "usize"),
                ParamType::Type(TypeExpr {
                    kind: TypeKind::Named { path, .. },
                    ..
                }) => (name.clone(), path.last_ident()),
                _ => return None,
            };
            if let Some(record) = self.callees.records.get(kind) {
                for field in &record.fields {
                    let TypeKind::Named { path, .. } = &field.ty.kind else {
                        return None;
                    };
                    add(format!("{key}.{}", field.name), path.last_ident())?;
                }
            } else {
                add(key, kind)?;
            }
        }
        for req in self
            .entry
            .contracts
            .iter()
            .filter(|c| c.kind == ContractKind::Req)
        {
            if !eval_concrete_bool(&req.expr, &inputs, &inputs, None, self.callees, 0)? {
                return None;
            }
        }
        Some(inputs)
    }

    fn replay(&self, check: &mut ConcreteCheck<'_>) -> Option<BTreeMap<String, String>> {
        let mut env = self.inputs()?;
        let inputs = env
            .iter()
            .map(|(key, value)| (key.clone(), value.display()))
            .collect();
        // Even when evaluation stops later, the specified site must have been reached.
        let _ = eval_block_concrete(&self.decl.body, &mut env, self.callees, 0, Some(check));
        Some(inputs)
    }

    pub(super) fn replay_call(
        &self,
        span: Span,
        callee: &str,
        req: &Expr,
    ) -> Option<ValidatedCounterexample> {
        let mut check = ConcreteCheck::Call {
            span,
            callee,
            req,
            violated: false,
        };
        let inputs = self.replay(&mut check)?;
        matches!(check, ConcreteCheck::Call { violated: true, .. }).then(|| {
            ValidatedCounterexample {
                validated: true,
                inputs,
                observed: BTreeMap::from([("precondition".into(), "false".into())]),
                expected: BTreeMap::from([("precondition".into(), "true".into())]),
            }
        })
    }

    pub(super) fn replay_arithmetic(&mut self, ty: &str, span: Span) -> Option<()> {
        let mut check = ConcreteCheck::Arithmetic { span, result: None };
        let (lo, hi) = integer_limits(ty)?;
        if let Some(inputs) = self.replay(&mut check)
            && let ConcreteCheck::Arithmetic {
                result: Some(value),
                ..
            } = check
            && !(lo..=hi).contains(&value)
        {
            let ob = self.obligations.last_mut()?;
            ob.code = "V0108";
            ob.kind = "integer_overflow";
            ob.message = format!("The result {value} is outside the range of {ty}.");
            ob.status = ProofStatus::Refuted {
                counterexample: ValidatedCounterexample {
                    validated: true,
                    inputs,
                    observed: BTreeMap::from([("result".into(), value.to_string())]),
                    expected: BTreeMap::from([("range".into(), format!("[{lo}, {hi}]"))]),
                },
            };
        }
        Some(())
    }

    pub(super) fn replay_postcondition(&mut self, expr: &Expr) -> Option<()> {
        if let Some(inputs) = self.inputs()
            && let Some(counterexample) =
                eval_concrete_witness(self.entry, self.decl, self.callees, expr, &inputs)
        {
            let ob = self.obligations.last_mut()?;
            ob.code = "V0104";
            ob.kind = "postcondition_failed";
            ob.message = format!("Postcondition of `{}` refuted on replay.", self.qname);
            ob.status = ProofStatus::Refuted { counterexample };
        }
        Some(())
    }

    pub(super) fn zero_divisor(&mut self, s: &State, span: Span) -> Option<()> {
        // The divisor is known to be zero. Only an unreachable site is safe.
        self.prove(s, &vec![], "nonzero_divisor", span)?;
        let mut check = ConcreteCheck::ZeroDivisor {
            span,
            reached: false,
        };
        if let Some(inputs) = self.replay(&mut check)
            && matches!(check, ConcreteCheck::ZeroDivisor { reached: true, .. })
        {
            let ob = self.obligations.last_mut()?;
            ob.code = "V0108";
            ob.message = "Integer divisor is zero.".into();
            ob.status = ProofStatus::Refuted {
                counterexample: ValidatedCounterexample {
                    validated: true,
                    inputs,
                    observed: BTreeMap::from([("divisor".into(), "0".into())]),
                    expected: BTreeMap::from([("divisor".into(), "nonzero".into())]),
                },
            };
        }
        Some(())
    }
}
