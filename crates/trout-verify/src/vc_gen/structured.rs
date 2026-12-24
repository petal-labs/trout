//! Inductive VCs over integers. Slice reads are symbolic values indexed by an array version
//! and an affine index. A bounded universal premise can be instantiated only under its range.
use super::*;
mod exec;
mod specialize;
mod terms;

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
    calls_only: bool,
    qname: &'a str,
    hash: &'a str,
    policy: &'a VerifierPolicy,
    callees: BTreeMap<String, &'a FnDecl>,
    obligations: Vec<ObligationResult>,
    selects: Vec<(usize, LinExpr, LinExpr)>,
    serial: usize,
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

fn integer_range(n: &LinExpr, ty: &str) -> Option<Formula> {
    let (lo, hi): (i128, i128) = match ty {
        "i8" => (i8::MIN.into(), i8::MAX.into()),
        "i16" => (i16::MIN.into(), i16::MAX.into()),
        "i32" => (i32::MIN.into(), i32::MAX.into()),
        "i64" | "isize" => (i64::MIN.into(), i64::MAX.into()),
        "len" => (0, i64::MAX.into()),
        "u8" => (0, u8::MAX.into()),
        "u16" => (0, u16::MAX.into()),
        "u32" => (0, u32::MAX.into()),
        "u64" | "usize" => (0, u64::MAX.into()),
        _ => return None,
    };
    dnf_and(
        &le(&LinExpr::from_const(lo), n)?,
        &le(n, &LinExpr::from_const(hi))?,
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
        LinExpr::from_var(format!("ssa{}", self.serial))
    }

    fn prove(&mut self, s: &State, goal: &Formula, kind: &'static str, span: Span) -> Option<()> {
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
                _ => unknown("the path assumptions do not establish the obligation"),
            };
            let proven = proof.is_proven();
            status = Some(proof);
            if !proven {
                break;
            }
        }
        let status=status.unwrap_or_else(||super::super::prove_via_alethe(
            "(assume h1 (not (= 0 0)))\n(step t1 (= 0 0) :rule refl)\n(step t2 (cl) :rule resolution :premises (h1 t1))",
            &format!("(vc {} {kind} {span:?} empty-disjunction)",self.qname),self.hash,self.policy,ProofTier::Tier0Builtin));
        self.obligations.push(ObligationResult {
            code: if status.is_proven() { "V0104" } else { "V0402" },
            kind,
            message: format!("{}: {}", self.qname, kind.replace('_', " ")),
            span,
            contract_span: Some(span),
            status,
        });
        Some(())
    }

    fn check_clause(
        &mut self,
        s: &mut State,
        e: &Expr,
        kind: &'static str,
    ) -> Option<&mut ObligationResult> {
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
            return self.check_clause(&mut bound, body, kind);
        }
        let formula = self.formula(s, e)?;
        self.prove(s, &formula, kind, e.span)?;
        self.obligations.last_mut()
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

    fn start(&mut self, sig: &FnSig, stmts: &[Stmt], tail: Option<&Expr>) -> Option<()> {
        let mut s = State {
            guards: truth(),
            ..State::default()
        };
        for p in &sig.params {
            if let Param::Named {
                name,
                ty: ParamType::Type(t),
                ..
            } = p
            {
                let n = self.fresh();
                s.env.insert(name.clone(), n.clone());
                if let Some(element) = element_name(t) {
                    s.types.insert(format!("{name}[]"), element.into());
                }
                let len = match &t.kind {
                    TypeKind::Named { path, .. } => {
                        let ty = path.last_ident();
                        s.types.insert(name.clone(), ty.into());
                        if let Some(range) = integer_range(&n, ty) {
                            assume(&mut s, &range)?;
                        }
                        match ty {
                            "Slice" | "MutSlice" | "Str" | "Bytes" => Some(self.fresh()),
                            "f64" | "f32" | "real" => return None,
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
                    assume(&mut s, &integer_range(&len, "len")?)?;
                    s.env.insert(format!("{name}__len"), len);
                    self.serial += 1;
                    s.arrays.insert(name.clone(), self.serial);
                }
            }
        }
        for c in sig.contracts.iter().filter(|c| c.kind == ContractKind::Req) {
            self.premise(&mut s, &c.expr)?;
        }
        let old = s.env.clone();
        for mut path in self.execute(stmts, tail, vec![s], true)? {
            if let Control::Return(v) = &path.control {
                path.env.insert("ret".into(), v.clone());
            }
            for (key, v) in &old {
                path.env.insert(format!("old__{key}"), v.clone());
            }
            for c in sig.contracts.iter().filter(|c| c.kind == ContractKind::Ens) {
                self.check_clause(&mut path, &c.expr, "postcondition_proven")?;
            }
        }
        Some(())
    }
}

pub(crate) use exec::call_prefix;

/// Callable non-test functions by name and methods by `Type::method`. Test code is left
/// out: non-test builds strip it (`trout_check::strip_test_items`), so a caller must never
/// be verified against a test member's contract or body. The checker refuses duplicate
/// definitions (`E0319`), so every key names exactly one definition.
pub(crate) fn index_callees(files: &[SourceFile]) -> BTreeMap<String, &FnDecl> {
    let mut callees = BTreeMap::new();
    for item in files
        .iter()
        .flat_map(|f| &f.items)
        .filter(|i| !trout_check::verifier_skips(&i.attrs))
    {
        match &item.kind {
            TopItemKind::Fn(f) => {
                callees.insert(f.sig.name.clone(), f);
            }
            TopItemKind::Impl(i) => {
                for m in &i.members {
                    if let ImplMemberKind::Fn(f) = &m.kind
                        && !trout_check::verifier_skips(&m.attrs)
                    {
                        let name = match &i.for_type {
                            Some(TypeExpr {
                                kind: TypeKind::Named { path, .. },
                                ..
                            }) => path.last_ident(),
                            _ => i.path.last_ident(),
                        };
                        callees.insert(format!("{name}::{}", f.sig.name), f);
                    }
                }
            }
            _ => {}
        }
    }
    callees
}

pub(crate) fn verify<'a>(
    qname: &'a str,
    sig: &'a FnSig,
    decl: &'a FnDecl,
    files: &'a [SourceFile],
    hash: &'a str,
    policy: &'a VerifierPolicy,
) -> Option<Vec<ObligationResult>> {
    let callees = index_callees(files);
    let has_ens = sig.contracts.iter().any(|c| c.kind == ContractKind::Ens);
    let full = exec::applies(sig, decl, &callees);
    let whole = (decl.body.stmts.as_slice(), decl.body.tail.as_deref());
    let (stmts, tail) = if full {
        whole
    } else {
        let prefix = call_prefix(&decl.body, &callees)?;
        if has_ens { whole } else { prefix }
    };
    let mut annotated_loop = false;
    exec::visit_block(&decl.body, &mut |e| {
        if let ExprKind::For { contracts, .. } | ExprKind::While { contracts, .. } = &e.kind {
            annotated_loop |= !contracts.is_empty();
        }
    });
    let mut engine = Engine {
        calls_only: !full && !has_ens,
        executable: false,
        checked_arithmetic: annotated_loop || !sig.contracts.is_empty(),
        qname,
        hash,
        policy,
        callees,
        obligations: vec![],
        selects: vec![],
        serial: 0,
        depth: 0,
        checking_fact: false,
        has_ens,
    };
    if engine.start(sig, stmts, tail).is_none() {
        engine.obligations.push(ObligationResult {
            code: "V0402",
            kind: "unsupported_obligation",
            message: format!("Could not extract a bounded integer VC for {qname}"),
            span: decl.sig.span,
            contract_span: None,
            status: unknown("unsupported expression or symbolic path budget exhausted"),
        });
    }
    Some(engine.obligations)
}
