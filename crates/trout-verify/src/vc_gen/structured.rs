//! Inductive VCs over integers. Slice reads are symbolic values indexed by an array version
//! and an affine index. A bounded universal premise can be instantiated only under its range.
use super::*;
mod exec;
mod opaque;
pub(super) mod pool;
mod replay;
mod specialize;
mod terms;
pub(crate) use specialize::call_target;
pub(super) use specialize::forwarded_target;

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

#[derive(Clone)]
struct Blocked {
    span: Span,
    kind: &'static str,
    reason: String,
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
    // A contract-free, non-specialized function: an unprovable plain index into a
    // runtime-checked sequence is discharged by the trap-105 check instead of unknown.
    runtime_bounds: bool,
    // Nothing in the function has to be proven, so code without a model only loses precision.
    lenient: bool,
    // A closure changes its surroundings, so no fact survives a later call.
    abandoned: bool,
    // Spans of the indexes that some path reaches in range.
    in_range: BTreeSet<(usize, usize)>,
    // What `dec` is on entry. Every recursive call has to get below it.
    measure: Option<LinExpr>,
    // Why the proof stopped, from the first expression without a model.
    blocked: Option<Blocked>,
    // Nesting of contract evaluation. An index inside a contract is never runtime-checked.
    spec: usize,
    // The call in the function being verified whose callee is being inlined.
    site: Option<Span>,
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
fn either(mut a: Formula, b: Formula) -> Option<Formula> {
    a.extend(b);
    (a.len() <= MAX_PATHS).then_some(a)
}
fn negate(f: &Formula) -> Option<Formula> {
    let mut d = truth();
    for row in f {
        let mut inverse = Vec::new();
        for atom in row {
            inverse.extend(lt(&LinExpr::from_const(0), &atom.lhs)?);
        }
        d = dnf_and(&d, &inverse)?;
    }
    Some(d)
}
fn range(lo: &LinExpr, v: &LinExpr, hi: &LinExpr) -> Option<Formula> {
    dnf_and(&le(lo, v)?, &lt(v, hi)?)
}
fn assume(s: &mut State, f: &Formula) -> Option<()> {
    s.guards = dnf_and(&s.guards, f)?;
    Some(())
}

fn element_name(t: &TypeExpr) -> Option<std::borrow::Cow<'_, str>> {
    let e = match &t.kind {
        TypeKind::Array { elem, .. } => elem.as_ref(),
        TypeKind::Named { path, args, .. }
            if matches!(path.owner_key().as_ref(), "Slice" | "MutSlice") =>
        {
            let TypeArg::Type(e) = args.first()? else {
                return None;
            };
            e
        }
        TypeKind::Named { path, .. } if matches!(path.owner_key().as_ref(), "Str" | "Bytes") => {
            return Some("u8".into());
        }
        _ => return None,
    };
    if let TypeKind::Named { path, .. } = &e.kind {
        Some(path.owner_key())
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

fn integer_range(n: &LinExpr, ty: &str) -> Option<Formula> {
    let (lo, hi) = integer_limits(ty)?;
    dnf_and(
        &le(&LinExpr::from_i256(lo), n)?,
        &le(n, &LinExpr::from_i256(hi))?,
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

    fn prove(&mut self, s: &State, goal: &Formula, kind: &'static str, span: Span) -> Option<()> {
        self.model = None;
        let paths = dnf_and(&s.guards, &negate(goal)?)?;
        let mut status = None;
        for atoms in paths {
            let vc = format!(
                "(vc {} {kind} {} {atoms:?})",
                self.qname,
                self.obligations.len()
            );
            let proof = match solve_fourier_motzkin(&atoms) {
                FmResult::Unsat(w) => {
                    emit_and_check_farkas_cert(&atoms, &w, &vc, self.hash, self.policy)
                }
                FmResult::Sat(model) => {
                    self.model = Some(model);
                    unknown("the path assumptions do not establish the obligation")
                }
                FmResult::Inconclusive => unknown("linear solver budget exhausted"),
            };
            let proven = proof.is_proven();
            status = Some(proof);
            if !proven {
                break;
            }
        }
        // No feasible path: nothing was checked, so the verdict is vacuously proven without a certificate.
        let status = status.unwrap_or_else(ProofStatus::proven_without_certificate);
        let kind = if kind == "postcondition_proven" && !status.is_proven() {
            "postcondition_unknown"
        } else {
            kind
        };
        self.obligations.push(ObligationResult {
            code: if status.is_proven() { "V0104" } else { "V0402" },
            kind,
            message: format!("{}: {}", self.qname, kind.replace('_', " ")),
            span: self.site.unwrap_or(span),
            contract_span: Some(span),
            status,
        });
        Some(())
    }

    fn check_clause(&mut self, s: &mut State, e: &Expr, kind: &'static str) -> Option<()> {
        self.spec += 1;
        let result = self.check_clause_in_spec(s, e, kind);
        self.spec -= 1;
        result
    }

    fn check_clause_in_spec(&mut self, s: &mut State, e: &Expr, kind: &'static str) -> Option<()> {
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
            assume(&mut bound, &range(&lo, &witness, &hi)?)?;
            bound.env.insert(var.clone(), witness);
            return self.check_clause_in_spec(&mut bound, body, kind);
        }
        let formula = self.formula(s, e)?;
        self.prove(s, &formula, kind, e.span)
    }

    fn premise(&mut self, s: &mut State, e: &Expr) -> Option<()> {
        self.spec += 1;
        let result = self.premise_in_spec(s, e);
        self.spec -= 1;
        result
    }

    fn premise_in_spec(&mut self, s: &mut State, e: &Expr) -> Option<()> {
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
            assume(&mut witness, &range(&lo, &i, &hi)?)?;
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
            assume(s, &formula)?;
        }
        Some(())
    }

    /// The facts that hold on entry.
    fn entry_state(&mut self, sig: &FnSig) -> Option<State> {
        let mut s = State {
            guards: truth(),
            ..State::default()
        };
        for p in &sig.params {
            if let Param::Receiver { .. } = p
                && let Some(ty) = self.callees.receiver_type(&self.decl.body)
            {
                s.types.insert("self".into(), ty.into());
                self.fields(&mut s, "self", ty)?;
            }
            if let Param::Named {
                name,
                ty: ParamType::StackPool,
                ..
            } = p
            {
                let rem = LinExpr::from_var(format!("{name}.remaining"));
                assume(&mut s, &integer_range(&rem, "usize")?)?;
                s.pools.insert(name.clone(), rem);
            }
            if let Param::Named {
                name,
                ty: ParamType::Type(t),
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
                        let owner = path.owner_key();
                        let ty = owner.as_ref();
                        s.types.insert(name.clone(), ty.into());
                        if let Some(range) = integer_range(&n, ty) {
                            assume(&mut s, &range)?;
                        } else if ty == "bool" {
                            assume(
                                &mut s,
                                &range(&LinExpr::from_const(0), &n, &LinExpr::from_const(2))?,
                            )?;
                        } else {
                            self.fields(&mut s, name, ty)?;
                        }
                        match ty {
                            "Slice" | "MutSlice" | "Str" | "Bytes" => Some(self.fresh()),
                            "f64" | "f32" | "real" if !self.lenient => {
                                self.note(t.span, || format!("{name}: {ty}"));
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
                if let Some(ty) = specialize::spec_type(t, &sig.generics) {
                    s.types.insert(name.clone(), ty);
                }
                if let Some(len) = len {
                    assume(&mut s, &integer_range(&len, "len")?)?;
                    s.env.insert(format!("{name}.len"), len);
                    self.serial += 1;
                    s.arrays.insert(name.clone(), self.serial);
                }
            }
        }
        for c in sig.contracts.iter().filter(|c| c.kind == ContractKind::Req) {
            self.premise(&mut s, &c.expr)?;
        }
        Some(s)
    }

    fn fields(&mut self, s: &mut State, name: &str, ty: &str) -> Option<()> {
        let Some(record) = self.callees.record(ty) else {
            return Some(());
        };
        for field in &record.fields {
            let key = format!("{name}.{}", field.name);
            if let Some(ty) = specialize::spec_type(&field.ty, &record.generics) {
                s.types.insert(key, ty);
            } else if let TypeKind::Named { path, .. } = &field.ty.kind {
                let value = LinExpr::from_var(&key);
                if let Some(bounds) = integer_range(&value, path.last_ident()) {
                    assume(s, &bounds)?;
                    s.types.insert(key.clone(), path.last_ident().into());
                    s.env.insert(key, value);
                } else if self.callees.record(&path.owner_key()).is_some() {
                    s.types.insert(key, path.owner_key().into_owned());
                }
            }
        }
        Some(())
    }

    /// Remembers the innermost expression without a model, which is the first one reported.
    fn note(&mut self, span: Span, text: impl FnOnce() -> String) {
        if self.blocked.is_none() {
            self.blocked = Some(Blocked {
                span: self.site.unwrap_or(span),
                kind: "unsupported_obligation",
                reason: format!("no model for `{}`", text()),
            });
        }
    }

    /// The clause that `self.measure` has the entry value of.
    fn measure_clause(&self) -> Option<&ContractClause> {
        crate::measure(self.entry, &self.decl.sig.contracts)
    }

    fn start(&mut self, sig: &FnSig, stmts: &[Stmt], tail: Option<&Expr>) -> Option<()> {
        let mut s = self.entry_state(sig)?;
        for contracts in [&sig.contracts, &self.decl.sig.contracts] {
            let mut dec = contracts.iter().filter(|c| c.kind == ContractKind::Dec);
            if let (Some(_), Some(second)) = (dec.next(), dec.next()) {
                self.blocked = Some(Blocked {
                    span: second.span,
                    kind: "unsupported_obligation",
                    reason: "a function can have only one `dec` clause".into(),
                });
                return None;
            }
        }
        if let Some(dec) = self.measure_clause().cloned() {
            self.spec += 1;
            let value = self.linear(&mut s, &dec.expr);
            self.spec -= 1;
            self.measure = Some(value?);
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

/// How much of a function the engine takes on.
#[derive(Clone, Copy)]
pub(crate) enum Scope {
    /// Only the requirements of the calls it makes.
    Calls,
    /// The constructs this engine is meant for, and otherwise just the calls.
    Auto,
    /// The whole body, whatever it contains.
    Whole,
}

pub(crate) fn verify<'a>(
    qname: &'a str,
    sig: &'a FnSig,
    decl: &'a FnDecl,
    callees: &'a Callees<'a>,
    hash: &'a str,
    policy: &'a VerifierPolicy,
    scope: Scope,
) -> Option<Vec<ObligationResult>> {
    let only_calls = matches!(scope, Scope::Calls);
    let has_ens = !only_calls && sig.contracts.iter().any(|c| c.kind == ContractKind::Ens);
    let full = matches!(scope, Scope::Whole) || !only_calls && exec::applies(sig, decl, callees);
    // Without an `ens`, a recursive function still promises to end if it has a `dec`.
    let full = full
        || !only_calls
            && crate::measure(sig, &decl.sig.contracts).is_some()
            && callees.recursive(&decl.body);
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
    // The dedicated prefix and moving-average proofs keep every obligation strict.
    let runtime_bounds = !only_calls && exec::contract_free(sig, decl, Some(&decl.sig));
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
        callees,
        obligations: vec![],
        selects: vec![],
        serial: 0,
        iterations_left: MAX_PATHS,
        depth: 0,
        checking_fact: false,
        has_ens,
        runtime_bounds,
        // A call with a requirement has to be modeled. So does a bound in a contract.
        lenient: runtime_bounds && calls.is_none(),
        abandoned: false,
        in_range: BTreeSet::new(),
        measure: None,
        blocked: None,
        spec: 0,
        site: None,
    };
    if engine.start(sig, stmts, tail).is_none() {
        if engine.lenient {
            return Some(engine.without_model(sig));
        }
        let (span, kind, message) = match engine.blocked.take() {
            Some(b) if b.kind == crate::MISSING_MEASURE => {
                (b.span, b.kind, format!("{qname}: {}", b.reason))
            }
            Some(b) => (
                b.span,
                b.kind,
                format!(
                    "Could not extract a bounded integer VC for {qname}: {}",
                    b.reason
                ),
            ),
            None => (
                decl.sig.span,
                "unsupported_obligation",
                format!("Could not extract a bounded integer VC for {qname}"),
            ),
        };
        engine.obligations.push(ObligationResult {
            code: "V0402",
            kind,
            message,
            span,
            contract_span: None,
            status: unknown("unsupported expression or symbolic path budget exhausted"),
        });
    }
    if runtime_bounds {
        for ob in &mut engine.obligations {
            if ob.kind == "index_bounds"
                && matches!(ob.status, ProofStatus::Unknown { .. })
                && engine.in_range.contains(&(ob.span.start, ob.span.end))
            {
                terms::check_at_runtime(ob, qname);
            }
        }
    }
    Some(engine.obligations)
}
