//! Inductive VCs over integers. Slice reads are symbolic values indexed by an array version
//! and an affine index. A bounded universal premise can be instantiated only under its range.
use super::*;
mod exec;
pub(super) mod pool;
mod replay;
mod specialize;
mod terms;
pub(super) use specialize::{call_target, forwarded_target};

type Formula = Vec<Vec<LinIneq>>;
type Env = BTreeMap<String, LinExpr>;
type Arrays = BTreeMap<String, usize>;
type Types = BTreeMap<String, String>;

#[derive(Clone)]
struct Universal {
    var: String,
    body: Expr,
    lo: LinExpr,
    hi: LinExpr,
    env: Env,
    arrays: Arrays,
    types: Types,
}

#[derive(Clone, Default)]
struct State {
    env: Env,
    callbacks: BTreeMap<String, String>,
    pools: Env,
    arrays: Arrays,
    types: Types,
    facts: Vec<Universal>,
    guards: Formula,
    control: Control,
}

#[derive(Clone, Default)]
enum Control {
    #[default]
    Next,
    Return(LinExpr),
    Break,
    Continue,
}

struct Engine<'a> {
    entry: &'a FnSig,
    decl: &'a FnDecl,
    // Only the most recent obligation can supply a candidate for replay.
    // A missing model also covers solver limits and rejected certificates.
    model: Option<BTreeMap<String, Rat>>,
    calls_only: bool,
    qname: &'a str,
    hash: &'a str,
    policy: &'a VerifierPolicy,
    budget: SolverBudget,
    abort: Option<(UnknownReason, String, Span)>,
    callees: &'a Callees<'a>,
    obligations: Vec<ObligationResult>,
    selects: Vec<(usize, LinExpr, LinExpr)>,
    serial: usize,
    iterations_left: usize,
    depth: usize,
    checking_fact: bool,
    has_ens: bool,
    checked_arithmetic: bool,
    executable: bool,
}

fn truth() -> Formula {
    vec![vec![]]
}
fn le(a: &LinExpr, b: &LinExpr) -> Option<Formula> {
    Some(vec![vec![LinIneq::le(a, b)?]])
}
fn lt(a: &LinExpr, b: &LinExpr) -> Option<Formula> {
    le(&a.add(&LinExpr::from_const(1))?, b)
}
fn either(mut a: Formula, b: Formula, max_clauses: usize) -> Option<Formula> {
    a.extend(b);
    (a.len() <= max_clauses).then_some(a)
}
fn negate(f: &Formula, max_clauses: usize) -> Option<Formula> {
    let mut d = truth();
    for row in f {
        let mut inverse = Vec::new();
        for atom in row {
            inverse.extend(lt(&LinExpr::from_const(0), &atom.lhs)?);
        }
        d = dnf_and(&d, &inverse, max_clauses)?;
    }
    Some(d)
}
fn range(lo: &LinExpr, v: &LinExpr, hi: &LinExpr, max_clauses: usize) -> Option<Formula> {
    dnf_and(&le(lo, v)?, &lt(v, hi)?, max_clauses)
}
fn assume(s: &mut State, f: &Formula, max_clauses: usize) -> Option<()> {
    s.guards = dnf_and(&s.guards, f, max_clauses)?;
    Some(())
}

fn element_name(t: &TypeExpr) -> Option<&str> {
    let e = match &t.kind {
        TypeKind::Array { elem, .. } => elem.as_ref(),
        TypeKind::Named { path, args, .. } if matches!(path.last_ident(), "Slice" | "MutSlice") => {
            let TypeArg::Type(e) = args.first()? else {
                return None;
            };
            e
        }
        TypeKind::Named { path, .. } if matches!(path.last_ident(), "Str" | "Bytes") => {
            return Some("u8");
        }
        _ => return None,
    };
    if let TypeKind::Named { path, .. } = &e.kind {
        Some(path.last_ident())
    } else {
        None
    }
}

pub(super) fn integer_limits(ty: &str) -> Option<(I256, I256)> {
    let (lo, hi) = match ty {
        "i8" => (
            I256::from_i128(i8::MIN.into()),
            I256::from_i128(i8::MAX.into()),
        ),
        "i16" => (
            I256::from_i128(i16::MIN.into()),
            I256::from_i128(i16::MAX.into()),
        ),
        "i32" => (
            I256::from_i128(i32::MIN.into()),
            I256::from_i128(i32::MAX.into()),
        ),
        "i64" | "isize" => (
            I256::from_i128(i64::MIN.into()),
            I256::from_i128(i64::MAX.into()),
        ),
        "i128" => (I256::from_i128(i128::MIN), I256::from_i128(i128::MAX)),
        "len" => (I256::ZERO, I256::from_i128(i64::MAX.into())),
        "u8" => (I256::ZERO, I256::from_i128(u8::MAX.into())),
        "u16" => (I256::ZERO, I256::from_i128(u16::MAX.into())),
        "u32" => (I256::ZERO, I256::from_i128(u32::MAX.into())),
        "u64" | "usize" => (I256::ZERO, I256::from_i128(u64::MAX.into())),
        "u128" => (I256::ZERO, I256::from_u128(u128::MAX)),
        _ => return None,
    };
    Some((lo, hi))
}

pub(super) fn int_const_path(path: &Path) -> Option<I256> {
    if path.segments.len() == 2
        && let Some((lo, hi)) = integer_limits(&path.segments[0].name)
    {
        return match path.segments[1].name.as_str() {
            "MIN" => Some(lo),
            "MAX" => Some(hi),
            _ => None,
        };
    }
    None
}

fn integer_range(n: &LinExpr, ty: &str, max_clauses: usize) -> Option<Formula> {
    let (lo, hi) = integer_limits(ty)?;
    dnf_and(
        &le(&LinExpr::from_i256(lo), n)?,
        &le(n, &LinExpr::from_i256(hi))?,
        max_clauses,
    )
}

fn unknown(detail: &str) -> ProofStatus {
    ProofStatus::Unknown {
        reason: UnknownReason::UnsupportedTheory,
        detail: detail.into(),
    }
}

impl Engine<'_> {
    fn fresh(&mut self) -> LinExpr {
        self.serial += 1;
        LinExpr::from_var(format!("@ssa{}", self.serial))
    }

    pub(super) fn record_abort(
        &mut self,
        reason: UnknownReason,
        detail: impl Into<String>,
        span: Span,
    ) {
        if self.abort.is_none() {
            self.abort = Some((reason, detail.into(), span));
        }
    }

    pub(super) fn record_path_budget(&mut self, span: Span) {
        self.record_abort(
            UnknownReason::RlimitExceeded,
            format!(
                "symbolic path/DNF budget exhausted under rlimit {} (max_paths={}, max_dnf_clauses={}); raise `@rlimit(...)` or reduce branching",
                self.policy.rlimit, self.budget.max_paths, self.budget.max_dnf_clauses
            ),
            span,
        );
    }

    pub(super) fn assume_guarded(&mut self, s: &mut State, f: &Formula, span: Span) -> Option<()> {
        if assume(s, f, self.budget.max_dnf_clauses).is_none() {
            self.record_path_budget(span);
            return None;
        }
        Some(())
    }

    fn prove(&mut self, s: &State, goal: &Formula, kind: &'static str, span: Span) -> Option<()> {
        self.model = None;
        let max_dnf = self.budget.max_dnf_clauses;
        let Some(neg_goal) = negate(goal, max_dnf) else {
            self.record_path_budget(span);
            return None;
        };
        let Some(paths) = dnf_and(&s.guards, &neg_goal, max_dnf) else {
            self.record_path_budget(span);
            return None;
        };
        let mut status = None;
        for atoms in paths {
            let vc = format!(
                "(vc {} {kind} {} {atoms:?})",
                self.qname,
                self.obligations.len()
            );
            let proof = match solve_fourier_motzkin(&atoms, self.budget) {
                FmResult::Unsat(w) => {
                    emit_and_check_farkas_cert(&atoms, &w, &vc, self.hash, self.policy)
                }
                FmResult::Sat(model) => {
                    self.model = Some(model);
                    unknown("the path assumptions do not establish the obligation")
                }
                FmResult::Inconclusive => ProofStatus::Unknown {
                    reason: UnknownReason::RlimitExceeded,
                    detail: format!(
                        "linear solver budget exhausted under rlimit {} (max_fm_vars={}, max_fm_rows={}); raise `@rlimit(...)` or simplify the expression",
                        self.policy.rlimit, self.budget.max_fm_vars, self.budget.max_fm_rows
                    ),
                },
            };
            let proven = proof.is_proven();
            status = Some(proof);
            if !proven {
                break;
            }
        }
        // No feasible path: nothing was checked, so the verdict is vacuously proven without a certificate.
        let status = status.unwrap_or_else(ProofStatus::proven_without_certificate);
        let is_budget = matches!(
            &status,
            ProofStatus::Unknown {
                reason: UnknownReason::RlimitExceeded,
                ..
            }
        );
        let kind = if is_budget {
            "solver_budget_exhausted"
        } else if kind == "postcondition_proven" && !status.is_proven() {
            "postcondition_unknown"
        } else {
            kind
        };
        let code = if status.is_proven() {
            "V0104"
        } else if is_budget {
            "V0401"
        } else {
            "V0402"
        };
        self.obligations.push(ObligationResult {
            code,
            kind,
            message: format!("{}: {}", self.qname, kind.replace('_', " ")),
            span,
            contract_span: Some(span),
            status,
        });
        Some(())
    }

    fn check_clause(&mut self, s: &mut State, e: &Expr, kind: &'static str) -> Option<()> {
        if let ExprKind::Quant {
            kind: QuantKind::Forall,
            var,
            domain,
            body,
        } = &e.kind
        {
            let (lo, hi) = self.range(s, domain)?;
            let witness = self.fresh();
            let mut bound = s.clone();
            let r = range(&lo, &witness, &hi, self.budget.max_dnf_clauses)?;
            self.assume_guarded(&mut bound, &r, e.span)?;
            bound.env.insert(var.clone(), witness);
            return self.check_clause(&mut bound, body, kind);
        }
        let formula = self.formula(s, e)?;
        self.prove(s, &formula, kind, e.span)
    }

    fn premise(&mut self, s: &mut State, e: &Expr) -> Option<()> {
        if let ExprKind::Quant {
            kind: QuantKind::Forall,
            var,
            domain,
            body,
        } = &e.kind
        {
            let (lo, hi) = self.range(s, domain)?;
            // A quantified premise itself must be well-defined throughout its range.
            let mut witness = s.clone();
            let i = self.fresh();
            let r = range(&lo, &i, &hi, self.budget.max_dnf_clauses)?;
            self.assume_guarded(&mut witness, &r, e.span)?;
            witness.env.insert(var.clone(), i);
            self.formula(&mut witness, body)?;
            s.facts.push(Universal {
                var: var.clone(),
                body: (**body).clone(),
                lo,
                hi,
                env: s.env.clone(),
                arrays: s.arrays.clone(),
                types: s.types.clone(),
            });
        } else {
            let formula = self.formula(s, e)?;
            self.assume_guarded(s, &formula, e.span)?;
        }
        Some(())
    }

    fn start(&mut self, sig: &FnSig, stmts: &[Stmt], tail: Option<&Expr>) -> Option<()> {
        let max_dnf = self.budget.max_dnf_clauses;
        let mut s = State {
            guards: truth(),
            ..State::default()
        };
        for p in &sig.params {
            if let Param::Named {
                name,
                ty: ParamType::StackPool,
                span,
                ..
            } = p
            {
                let rem = LinExpr::from_var(format!("{name}.remaining"));
                let r = integer_range(&rem, "usize", max_dnf)?;
                self.assume_guarded(&mut s, &r, *span)?;
                s.pools.insert(name.clone(), rem);
            }
            if let Param::Named {
                name,
                ty: ParamType::Type(t),
                span,
                ..
            } = p
            {
                let n = LinExpr::from_var(name);
                s.env.insert(name.clone(), n.clone());
                if let Some(element) = element_name(t) {
                    s.types.insert(format!("{name}[]"), element.into());
                }
                let len = match &t.kind {
                    TypeKind::Named { path, .. } => {
                        let ty = path.last_ident();
                        s.types.insert(name.clone(), ty.into());
                        if let Some(r) = integer_range(&n, ty, max_dnf) {
                            self.assume_guarded(&mut s, &r, *span)?;
                        } else if ty == "bool" {
                            let r = range(
                                &LinExpr::from_const(0),
                                &n,
                                &LinExpr::from_const(2),
                                max_dnf,
                            )?;
                            self.assume_guarded(&mut s, &r, *span)?;
                        } else if let Some(record) = self.callees.records.get(ty) {
                            for field in &record.fields {
                                let key = format!("{name}.{}", field.name);
                                let value = LinExpr::from_var(&key);
                                if let TypeKind::Named { path, .. } = &field.ty.kind
                                    && let Some(bounds) =
                                        integer_range(&value, path.last_ident(), max_dnf)
                                {
                                    self.assume_guarded(&mut s, &bounds, *span)?;
                                    s.types.insert(key.clone(), path.last_ident().into());
                                    s.env.insert(key, value);
                                }
                            }
                        }
                        match ty {
                            "Slice" | "MutSlice" | "Str" | "Bytes" => Some(self.fresh()),
                            "f64" | "f32" | "real" => {
                                self.record_abort(
                                    UnknownReason::UnsupportedTheory,
                                    format!(
                                        "floating-point `{ty}` parameter `{name}` is outside the Tier 0 integer verifier fragment; use fixed-point integers or isolate under `@unverified`"
                                    ),
                                    *span,
                                );
                                return None;
                            }
                            _ => None,
                        }
                    }
                    TypeKind::Array { len, .. } => Some(self.linear(&mut s, len)?),
                    TypeKind::Fn { effects, .. } if effects.is_empty() => {
                        s.types.insert(name.clone(), "closure".into());
                        None
                    }
                    _ => None,
                };
                if let Some(len) = len {
                    let r = integer_range(&len, "len", max_dnf)?;
                    self.assume_guarded(&mut s, &r, *span)?;
                    s.env.insert(format!("{name}.len"), len);
                    self.serial += 1;
                    s.arrays.insert(name.clone(), self.serial);
                }
            }
        }
        for c in sig.contracts.iter().filter(|c| c.kind == ContractKind::Req) {
            self.premise(&mut s, &c.expr)?;
        }
        let old = s.env.clone();
        let paths = self.execute(stmts, tail, vec![s], true)?;
        if self.calls_only {
            return Some(());
        }
        for mut path in paths {
            if let Control::Return(v) = &path.control {
                path.env.insert("ret".into(), v.clone());
            }
            for (key, v) in &old {
                path.env.insert(format!("old.{key}"), v.clone());
            }
            for c in sig.contracts.iter().filter(|c| c.kind == ContractKind::Ens) {
                self.check_clause(&mut path, &c.expr, "postcondition_proven")?;
                self.replay_postcondition(&c.expr)?;
            }
        }
        Some(())
    }
}

pub(crate) use exec::call_prefix;

pub(crate) fn verify<'a>(
    qname: &'a str,
    sig: &'a FnSig,
    decl: &'a FnDecl,
    callees: &'a Callees<'a>,
    hash: &'a str,
    policy: &'a VerifierPolicy,
    only_calls: bool,
) -> Option<Vec<ObligationResult>> {
    let has_ens = !only_calls && sig.contracts.iter().any(|c| c.kind == ContractKind::Ens);
    let full = !only_calls && exec::applies(sig, decl, callees);
    let whole = (decl.body.stmts.as_slice(), decl.body.tail.as_deref());
    let calls = call_prefix(decl, callees);
    let (stmts, tail) = if full {
        whole
    } else {
        let prefix = calls?;
        if has_ens { whole } else { prefix }
    };
    // A bounds-only pass over an unannotated slice function does not promise
    // overflow freedom. A contract or a call obligation needs machine values.
    let mut checked_arithmetic = calls.is_some() || !sig.contracts.is_empty();
    exec::visit_block(&decl.body, &mut |e| {
        if let ExprKind::For { contracts, .. } | ExprKind::While { contracts, .. } = &e.kind {
            checked_arithmetic |= !contracts.is_empty();
        }
    });
    let budget = SolverBudget::from_rlimit(policy.rlimit);
    let mut engine = Engine {
        entry: sig,
        decl,
        model: None,
        calls_only: !full && !has_ens,
        executable: false,
        checked_arithmetic,
        qname,
        hash,
        policy,
        budget,
        abort: None,
        callees,
        obligations: vec![],
        selects: vec![],
        serial: 0,
        iterations_left: budget.max_paths,
        depth: 0,
        checking_fact: false,
        has_ens,
    };
    if engine.start(sig, stmts, tail).is_none() {
        let (reason, detail, span) = engine.abort.unwrap_or_else(|| {
            (
                UnknownReason::UnsupportedTheory,
                "expression falls outside the Tier 0 integer verifier fragment (e.g. non-linear arithmetic, floats, or struct-element slices)".into(),
                decl.sig.span,
            )
        });
        let (code, kind) = match reason {
            UnknownReason::RlimitExceeded => ("V0401", "solver_budget_exhausted"),
            _ => ("V0402", "unsupported_obligation"),
        };
        engine.obligations.push(ObligationResult {
            code,
            kind,
            message: format!("Could not extract a bounded integer VC for {qname}: {detail}"),
            span,
            contract_span: None,
            status: ProofStatus::Unknown { reason, detail },
        });
    }
    Some(engine.obligations)
}
