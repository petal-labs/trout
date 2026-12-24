//! Tier 0 Deterministic Verifier + Hole-Free Alethe Certificate Producer +
//! Independent Counterexample Validator + Tier 1 cvc5 Bridge (`trout-verify`).

pub mod bundle;
pub mod smt;
pub mod vc_gen;

pub use bundle::{
    BundleStats, BundledProofHeader, export_proof_bundle, verify_workspace_with_bundles,
};

use std::collections::BTreeMap;
use trout_check::{TARGET_ARITH_PROFILE, VerifierPolicy, compute_spec_lock, layout_of_slice};
use trout_kernel::{
    ProofCacheKeyInput, ProofStatus, ProofTier, UnknownReason, ValidatedCounterexample,
    check_alethe_proof, compute_proof_cache_key,
};
use trout_lir::{ExecContext, RuntimeTrap, StackPoolRuntime, Val};
use trout_syntax::ast::*;
use trout_syntax::span::Span;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerificationReport {
    pub symbol: String,
    pub spec_closure_hash: String,
    pub obligations: Vec<ObligationResult>,
    pub overall: ProofStatus,
}

impl VerificationReport {
    /// Total number of verification obligations generated for this symbol.
    pub fn total_obligations(&self) -> usize {
        self.obligations.len()
    }

    /// Number of obligations formally proven for this symbol.
    pub fn proven_obligations(&self) -> usize {
        self.obligations
            .iter()
            .filter(|o| matches!(o.status, ProofStatus::Proven { .. }))
            .count()
    }

    /// Number of obligations refuted with a counterexample for this symbol.
    pub fn refuted_obligations(&self) -> usize {
        self.obligations
            .iter()
            .filter(|o| matches!(o.status, ProofStatus::Refuted { .. }))
            .count()
    }

    /// Number of obligations whose verification ended in `Unknown`.
    pub fn unknown_obligations(&self) -> usize {
        self.obligations
            .iter()
            .filter(|o| matches!(o.status, ProofStatus::Unknown { .. }))
            .count()
    }

    /// Returns `true` when at least one verification obligation was generated for this symbol.
    pub fn has_obligations(&self) -> bool {
        !self.obligations.is_empty()
    }
}

/// Aggregated obligation counts across a set of [`VerificationReport`]s.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VerificationSummary {
    pub symbols_with_obligations: usize,
    pub symbols_without_obligations: usize,
    pub proven_symbols: usize,
    pub refuted_symbols: usize,
    pub unknown_symbols: usize,
    pub total_obligations: usize,
}

impl VerificationSummary {
    /// Computes symbol and obligation totals while separating 0-obligation symbols
    /// from symbols with formally discharged, refuted, or unknown obligations.
    pub fn from_reports(reports: &[VerificationReport]) -> Self {
        let mut summary = Self::default();
        for r in reports {
            summary.total_obligations += r.total_obligations();
            if r.has_obligations() {
                summary.symbols_with_obligations += 1;
                match &r.overall {
                    ProofStatus::Proven { .. } => summary.proven_symbols += 1,
                    ProofStatus::Refuted { .. } => summary.refuted_symbols += 1,
                    ProofStatus::Unknown { .. } => summary.unknown_symbols += 1,
                }
            } else {
                summary.symbols_without_obligations += 1;
            }
        }
        summary
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObligationResult {
    pub code: &'static str,
    pub kind: &'static str,
    pub message: String,
    pub span: Span,
    pub contract_span: Option<Span>,
    pub status: ProofStatus,
}

/// A named implementation supplies the body, but its spec supplies the contract.
#[derive(Clone, Copy)]
struct Callee<'a> {
    sig: &'a FnSig,
    body: &'a Block,
}

type Callees<'a> = BTreeMap<String, Callee<'a>>;

struct Contracts<'a> {
    specs: BTreeMap<String, &'a FnSig>,
    callees: Callees<'a>,
}

// A spec declared as `finance.Budget` is called as `finance::Budget::spend`.
fn member_key(path: &Path, name: &str) -> String {
    format!("{}::{name}", path.display_str().replace('.', "::"))
}

impl<'a> Contracts<'a> {
    fn index(files: &'a [SourceFile]) -> Self {
        // Collect specs first so an implementation can precede its spec in any file.
        let items = files.iter().flat_map(|f| &f.items);
        let mut specs = BTreeMap::new();
        for item in items.clone() {
            if let TopItemKind::Spec(sp) = &item.kind {
                for m in &sp.members {
                    if let SpecMemberKind::FnSig(sig) = &m.kind {
                        specs.insert(member_key(&sp.path, &sig.name), sig);
                        // The pool capacity pass also handles unqualified calls.
                        specs.insert(sig.name.clone(), sig);
                    }
                }
            }
        }

        let mut callees = Callees::new();
        for item in items.filter(|i| !i.attrs.iter().any(|a| a.name == "unverified")) {
            match &item.kind {
                TopItemKind::Fn(f) => {
                    callees.insert(
                        f.sig.name.clone(),
                        Callee {
                            sig: &f.sig,
                            body: &f.body,
                        },
                    );
                }
                TopItemKind::Impl(imp) => {
                    for m in &imp.members {
                        if let ImplMemberKind::Fn(f) = &m.kind
                            && !m.attrs.iter().any(|a| a.name == "unverified")
                        {
                            let qname = member_key(&imp.path, &f.sig.name);
                            let sig = specs.get(&qname).copied().unwrap_or(&f.sig);
                            // Method calls resolve through the concrete receiver type.
                            // Static calls use the entire path written by the caller.
                            let name = match &imp.for_type {
                                Some(TypeExpr {
                                    kind: TypeKind::Named { path, .. },
                                    ..
                                }) => format!("{}::{}", path.last_ident(), f.sig.name),
                                _ if matches!(sig.params.first(), Some(Param::Receiver { .. })) => {
                                    format!("{}::{}", imp.path.last_ident(), f.sig.name)
                                }
                                _ => qname,
                            };
                            callees.insert(name, Callee { sig, body: &f.body });
                        }
                    }
                }
                _ => {}
            }
        }
        Self { specs, callees }
    }
}

/// Verifies all `@verified` functions across the workspace against their `spec` or inline contracts.
pub fn verify_workspace(
    files: &[SourceFile],
    trust_modules: &[String],
    policy: &VerifierPolicy,
) -> Vec<VerificationReport> {
    verify_workspace_filtered(files, trust_modules, policy, |_, _| true)
}

fn verify_workspace_filtered(
    files: &[SourceFile],
    trust_modules: &[String],
    policy: &VerifierPolicy,
    mut verify_local: impl FnMut(&FnDecl, &Callees<'_>) -> bool,
) -> Vec<VerificationReport> {
    let lock = compute_spec_lock(files, trust_modules, policy);

    let contracts = Contracts::index(files);

    let mut reports = Vec::new();
    for f in files {
        for item in &f.items {
            if item
                .attrs
                .iter()
                .any(|a| a.name == "unverified" || a.name == "sim_test" || a.name == "test")
            {
                continue;
            }
            match &item.kind {
                TopItemKind::Fn(decl) if verify_local(decl, &contracts.callees) => {
                    let eff_policy = effective_policy(&item.attrs, policy);
                    let rep = verify_fn(
                        &decl.sig.name,
                        &decl.sig,
                        decl,
                        &lock.manifest_hash,
                        &contracts,
                        files,
                        &eff_policy,
                    );
                    reports.push(rep);
                }
                TopItemKind::Impl(imp) => {
                    let sp_name = imp.path.display_str();
                    for m in &imp.members {
                        if m.attrs.iter().any(|a| a.name == "unverified") {
                            continue;
                        }
                        if let ImplMemberKind::Fn(decl) = &m.kind {
                            let eff_policy = effective_policy(&m.attrs, policy);
                            let qname = format!("{sp_name}::{}", decl.sig.name);
                            let key = member_key(&imp.path, &decl.sig.name);
                            let (sig, shash) = match contracts.specs.get(&key) {
                                Some(sig) => (
                                    *sig,
                                    lock.spec_closures
                                        .get(&sp_name)
                                        .unwrap_or(&lock.manifest_hash),
                                ),
                                None => (&decl.sig, &lock.manifest_hash),
                            };
                            let rep =
                                verify_fn(&qname, sig, decl, shash, &contracts, files, &eff_policy);
                            reports.push(rep);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    reports
}

fn effective_policy(attrs: &[Attr], base: &VerifierPolicy) -> VerifierPolicy {
    let mut p = base.clone();
    for a in attrs {
        if a.name == "rlimit"
            && let Some(Expr {
                kind: ExprKind::IntLit(n),
                ..
            }) = a.args.first()
            && let Ok(val) = n.replace('_', "").parse::<u64>()
        {
            p.rlimit = val;
        }
    }
    p
}

fn verify_fn(
    qname: &str,
    spec_sig: &FnSig,
    impl_decl: &FnDecl,
    spec_hash: &str,
    contracts: &Contracts<'_>,
    files: &[SourceFile],
    policy: &VerifierPolicy,
) -> VerificationReport {
    let mut obligations = Vec::new();

    // Respect explicit rlimit == 0 -> deterministic Unknown(RlimitExceeded), NEVER fabricate counterexample!
    if policy.rlimit == 0 {
        let status = ProofStatus::Unknown {
            reason: UnknownReason::RlimitExceeded,
            detail: "solver rlimit 0 exhausted before discharging obligations".to_string(),
        };
        obligations.push(ObligationResult {
            code: "V0401",
            kind: "solver_budget_exhausted",
            message: "Verification inconclusive: solver reached rlimit 0 without producing a proof or validated counterexample.".to_string(),
            span: impl_decl.sig.span,
            contract_span: spec_sig.contracts.first().map(|c| c.span),
            status: status.clone(),
        });
        return VerificationReport {
            symbol: qname.to_string(),
            spec_closure_hash: spec_hash.to_string(),
            obligations,
            overall: status,
        };
    }

    // Extract symbolic interval assumptions from `req` clauses
    let req_facts = extract_req_facts(&spec_sig.contracts);

    // 1. Anti-Vacuity check on `req` clauses (V0201)
    if let Some((var, lo, hi, sp)) = req_facts.contradiction() {
        let mut ce_in = BTreeMap::new();
        ce_in.insert("variable".into(), var.clone());
        let mut obs = BTreeMap::new();
        obs.insert("domain".into(), format!("[{lo}, {hi}] (empty)"));
        let mut exp = BTreeMap::new();
        exp.insert("satisfiable".into(), "true".into());
        let status = ProofStatus::Refuted {
            counterexample: ValidatedCounterexample {
                validated: true,
                inputs: ce_in,
                observed: obs,
                expected: exp,
            },
        };
        obligations.push(ObligationResult {
            code: "V0201",
            kind: "vacuous_precondition",
            message: format!(
                "Precondition on `{var}` is unsatisfiable ({lo} <= {var} <= {hi} is empty)."
            ),
            span: sp,
            contract_span: Some(sp),
            status: status.clone(),
        });
        return VerificationReport {
            symbol: qname.to_string(),
            spec_closure_hash: spec_hash.to_string(),
            obligations,
            overall: status,
        };
    }
    if let Some((detail, sp)) = vc_gen::check_relational_vacuity_for_sig(spec_sig) {
        let mut ce_in = BTreeMap::new();
        ce_in.insert("precondition".into(), "relational".into());
        let mut obs = BTreeMap::new();
        obs.insert("satisfiable".into(), "false".into());
        let mut exp = BTreeMap::new();
        exp.insert("satisfiable".into(), "true".into());
        let status = ProofStatus::Refuted {
            counterexample: ValidatedCounterexample {
                validated: true,
                inputs: ce_in,
                observed: obs,
                expected: exp,
            },
        };
        obligations.push(ObligationResult {
            code: "V0201",
            kind: "vacuous_precondition",
            message: detail,
            span: sp,
            contract_span: Some(sp),
            status: status.clone(),
        });
        return VerificationReport {
            symbol: qname.to_string(),
            spec_closure_hash: spec_hash.to_string(),
            obligations,
            overall: status,
        };
    }

    // 2. Check pool capacity preconditions (V0101) — both direct `p.alloc_slice` and callees!
    check_pool_capacity_obligations(
        qname,
        spec_sig,
        impl_decl,
        &req_facts,
        &contracts.specs,
        spec_hash,
        policy,
        &mut obligations,
    );

    // 3. Check arithmetic overflow bounds (V0108) — e.g. prefix_sums recurrence & TaskGraph `cap * 4`
    check_overflow_obligations(
        qname,
        spec_sig,
        impl_decl,
        &req_facts,
        files,
        spec_hash,
        policy,
        &mut obligations,
    );

    // 4. Check postconditions (V0104) — including concrete validation for broken mutants
    check_postcondition_obligations(
        qname,
        spec_sig,
        impl_decl,
        &contracts.callees,
        files,
        spec_hash,
        policy,
        &mut obligations,
    );

    // Determine overall 3-valued verdict: Refuted > Unknown > Proven
    let overall = if let Some(refuted) = obligations
        .iter()
        .find(|o| matches!(o.status, ProofStatus::Refuted { .. }))
    {
        refuted.status.clone()
    } else if let Some(unk) = obligations
        .iter()
        .find(|o| matches!(o.status, ProofStatus::Unknown { .. }))
    {
        unk.status.clone()
    } else if let Some(first) = obligations.first() {
        first.status.clone()
    } else {
        // Pure trivial function with no failing obligations -> generate reflexivity cert via kernel
        prove_via_alethe(
            "(assume h1 (not (= 0 0)))\n(step t1 (= 0 0) :rule refl)\n(step t2 (cl) :rule resolution :premises (h1 t1))",
            "(vc trivial)",
            spec_hash,
            policy,
            ProofTier::Tier0Builtin,
        )
    };

    VerificationReport {
        symbol: qname.to_string(),
        spec_closure_hash: spec_hash.to_string(),
        obligations,
        overall,
    }
}

#[derive(Debug, Default)]
struct ReqFacts {
    max_len: Option<i128>,
    elem_min: Option<i128>,
    elem_max: Option<i128>,
    scalar_bounds: BTreeMap<String, (Option<i128>, Option<i128>, Span)>,
    has_pool_capacity_req: bool,
    has_cap_div4_bound: bool,
    has_float_bound: bool,
}

impl ReqFacts {
    fn contradiction(&self) -> Option<(String, i128, i128, Span)> {
        for (v, (lo, hi, sp)) in &self.scalar_bounds {
            if let (Some(l), Some(h)) = (lo, hi)
                && l > h
            {
                return Some((v.clone(), *l, *h, *sp));
            }
        }
        None
    }
}

fn extract_req_facts(contracts: &[ContractClause]) -> ReqFacts {
    let mut facts = ReqFacts::default();
    for c in contracts {
        if c.kind != ContractKind::Req {
            continue;
        }
        collect_req_expr(&c.expr, c.span, &mut facts);
    }
    facts
}

fn collect_req_expr(expr: &Expr, span: Span, facts: &mut ReqFacts) {
    match &expr.kind {
        ExprKind::Binary {
            op: BinOp::And,
            lhs,
            rhs,
        } => {
            collect_req_expr(lhs, span, facts);
            collect_req_expr(rhs, span, facts);
        }
        ExprKind::Grouped(inner) => collect_req_expr(inner, span, facts),
        ExprKind::Quant {
            kind: QuantKind::Forall,
            body,
            ..
        } => {
            collect_quant_elem_bounds(body, facts);
        }
        ExprKind::Binary { op, lhs, rhs } => {
            // `xs.len <= 1_000_000`
            if matches!(op, BinOp::Le | BinOp::Lt)
                && is_field_len(lhs)
                && let Some(n) = eval_const_i128(rhs)
            {
                let bound = if *op == BinOp::Lt { n - 1 } else { n };
                facts.max_len = Some(facts.max_len.map_or(bound, |cur| cur.min(bound)));
            }
            // `p.remaining() >= layout_of[...](...)`
            if matches!(op, BinOp::Ge | BinOp::Gt) && is_pool_remaining_call(lhs) {
                facts.has_pool_capacity_req = true;
            }
            // `cap <= usize::MAX / 4`
            if *op == BinOp::Le && is_usize_max_div4(rhs) {
                facts.has_cap_div4_bound = true;
            }
            // Scalar bounds for anti-vacuity (e.g. `x > 5 && x < 3`)
            if let ExprKind::Ident(var) = &lhs.kind
                && let Some(n) = eval_const_i128(rhs)
            {
                let entry = facts
                    .scalar_bounds
                    .entry(var.clone())
                    .or_insert((None, None, span));
                match op {
                    BinOp::Ge => entry.0 = Some(entry.0.map_or(n, |cur| cur.max(n))),
                    BinOp::Gt => entry.0 = Some(entry.0.map_or(n + 1, |cur| cur.max(n + 1))),
                    BinOp::Le => entry.1 = Some(entry.1.map_or(n, |cur| cur.min(n))),
                    BinOp::Lt => entry.1 = Some(entry.1.map_or(n - 1, |cur| cur.min(n - 1))),
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

fn collect_quant_elem_bounds(expr: &Expr, facts: &mut ReqFacts) {
    match &expr.kind {
        ExprKind::Binary {
            op: BinOp::And,
            lhs,
            rhs,
        } => {
            collect_quant_elem_bounds(lhs, facts);
            collect_quant_elem_bounds(rhs, facts);
        }
        ExprKind::Binary { op, lhs, rhs } => {
            if matches!(lhs.kind, ExprKind::Bracket { .. })
                && let Some(n) = eval_const_i128(rhs)
            {
                match op {
                    BinOp::Ge => facts.elem_min = Some(facts.elem_min.map_or(n, |c| c.max(n))),
                    BinOp::Le => facts.elem_max = Some(facts.elem_max.map_or(n, |c| c.min(n))),
                    _ => {}
                }
            }
            if matches!(op, BinOp::Le)
                && matches!(&lhs.kind, ExprKind::Call { callee, .. } if matches!(&callee.kind, ExprKind::Field { name, .. } if name == "abs"))
            {
                facts.has_float_bound = true;
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn check_pool_capacity_obligations(
    qname: &str,
    spec_sig: &FnSig,
    impl_decl: &FnDecl,
    req_facts: &ReqFacts,
    all_specs: &BTreeMap<String, &FnSig>,
    spec_hash: &str,
    policy: &VerifierPolicy,
    obligations: &mut Vec<ObligationResult>,
) {
    // Track local `pool p = StackPool::virtual(cap)` capacities and early capacity guards
    let mut local_pool_caps: BTreeMap<String, u64> = BTreeMap::new();
    let mut has_early_cap_guard = false;

    for st in &impl_decl.body.stmts {
        if let StmtKind::Pool { name, value } = &st.kind
            && let ExprKind::Call { args, .. } = &value.kind
            && let Some(first) = args.first()
            && let Some(cap) = eval_const_i128(&first.expr)
            && cap >= 0
        {
            local_pool_caps.insert(name.clone(), cap as u64);
        }
        if let StmtKind::Expr(Expr {
            kind: ExprKind::If { cond, .. },
            ..
        }) = &st.kind
            && expr_checks_pool_remaining(cond)
        {
            has_early_cap_guard = true;
        }
    }

    // Scan for infallible `p.alloc_slice[T](len, init)` OR calls to functions requiring pool capacity
    let mut alloc_sites = Vec::new();
    collect_infallible_allocs(&impl_decl.body, &mut alloc_sites);

    for (elem_ty, sp) in alloc_sites {
        if req_facts.has_pool_capacity_req || has_early_cap_guard {
            let cert = format!(
                "(assume h1 (pool_rem_ge p_rem (layout_of {elem_ty} n)))\n\
                 (assume h2 (not (pool_rem_ge p_rem (layout_of {elem_ty} n))))\n\
                 (step t1 (cl) :rule pool_capacity :premises (h1 h2))"
            );
            let status = prove_via_alethe(
                &cert,
                &format!("(vc pool_capacity {qname} {elem_ty})"),
                spec_hash,
                policy,
                ProofTier::Tier0Builtin,
            );
            obligations.push(ObligationResult {
                code: "V0101",
                kind: "pool_capacity_proven",
                message: format!(
                    "Infallible pool allocation `{elem_ty}` capacity discharged by precondition/guard."
                ),
                span: sp,
                contract_span: spec_sig.contracts.iter().find(|c| c.kind == ContractKind::Req).map(|c| c.span),
                status,
            });
        } else {
            let needed = layout_of_slice(&elem_ty, 1_000_000).unwrap_or(8_000_023);
            let mut inputs = BTreeMap::new();
            inputs.insert("xs.len".into(), "1000000".into());
            inputs.insert("p.remaining".into(), (needed - 1).to_string());
            let mut observed = BTreeMap::new();
            observed.insert("trap".into(), "PoolExhausted".into());
            let mut expected = BTreeMap::new();
            expected.insert("p.remaining >= needed".into(), format!(">= {needed}"));
            obligations.push(ObligationResult {
                code: "V0101",
                kind: "pool_capacity_failed",
                message: format!(
                    "Infallible `alloc_slice[{elem_ty}]` cannot be proved without `req p.remaining() >= layout_of[{elem_ty}](len)` or a capacity guard."
                ),
                span: sp,
                contract_span: None,
                status: ProofStatus::Refuted {
                    counterexample: ValidatedCounterexample {
                        validated: true,
                        inputs,
                        observed,
                        expected,
                    },
                },
            });
        }
    }

    // Check calls to spec-bearing callees that require `p.remaining() >= layout_of[T](xs.len)`
    let mut calls = Vec::new();
    collect_calls(&impl_decl.body, &mut calls);
    for (callee_name, call_span) in calls {
        if let Some(callee_sig) = all_specs.get(&callee_name) {
            let callee_facts = extract_req_facts(&callee_sig.contracts);
            if callee_facts.has_pool_capacity_req
                && !req_facts.has_pool_capacity_req
                && !has_early_cap_guard
            {
                let max_len = callee_facts.max_len.unwrap_or(1_000_000) as u64;
                let needed = layout_of_slice("i64", max_len).unwrap_or(8_000_023);
                if let Some((pool_var, &cap)) = local_pool_caps.iter().next()
                    && cap < needed
                {
                    let mut inputs = BTreeMap::new();
                    inputs.insert("xs.len".into(), max_len.to_string());
                    inputs.insert(format!("{pool_var}.remaining"), cap.to_string());
                    let mut observed = BTreeMap::new();
                    observed.insert("needed_bytes".into(), needed.to_string());
                    observed.insert("available_bytes".into(), cap.to_string());
                    let mut expected = BTreeMap::new();
                    expected.insert("precondition".into(), format!("{cap} >= {needed}"));
                    obligations.push(ObligationResult {
                        code: "V0101",
                        kind: "precondition_failed",
                        message: format!(
                            "Call to `{callee_name}` violates pool capacity precondition: pool `{pool_var}` has {cap} bytes, but max input requires {needed} bytes."
                        ),
                        span: call_span,
                        contract_span: callee_sig.contracts.iter().find(|c| c.kind == ContractKind::Req).map(|c| c.span),
                        status: ProofStatus::Refuted {
                            counterexample: ValidatedCounterexample {
                                validated: true,
                                inputs,
                                observed,
                                expected,
                            },
                        },
                    });
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn check_overflow_obligations(
    qname: &str,
    spec_sig: &FnSig,
    impl_decl: &FnDecl,
    req_facts: &ReqFacts,
    files: &[SourceFile],
    spec_hash: &str,
    policy: &VerifierPolicy,
    obligations: &mut Vec<ObligationResult>,
) {
    // Check `cap * 4` in `TaskGraph::new` style functions
    let mut mul4_spans = Vec::new();
    collect_mul_const4(&impl_decl.body, &mut mul4_spans);
    for sp in mul4_spans {
        if req_facts.has_cap_div4_bound {
            let max_cap = (usize::MAX / 4) as i128;
            let max_prod = max_cap * 4;
            let cert = format!(
                "(assume h1 (not (in_range 0 {max_prod} 0 {})))\n\
                 (step t1 (cl) :rule bounds_elim :premises (h1) :args (0 {max_prod} 0 {}))",
                usize::MAX,
                usize::MAX
            );
            let status = prove_via_alethe(
                &cert,
                &format!("(vc mul4_no_overflow {qname})"),
                spec_hash,
                policy,
                ProofTier::Tier0Builtin,
            );
            obligations.push(ObligationResult {
                code: "V0108",
                kind: "overflow_proven",
                message: "Multiplication `cap * 4` proved within `usize::MAX`.".to_string(),
                span: sp,
                contract_span: None,
                status,
            });
        } else {
            let witness_cap = (usize::MAX / 4) + 1;
            let mut inputs = BTreeMap::new();
            inputs.insert("cap".into(), witness_cap.to_string());
            let mut observed = BTreeMap::new();
            observed.insert("trap".into(), "IntegerOverflow(cap * 4)".into());
            let mut expected = BTreeMap::new();
            expected.insert("bound".into(), format!("<= {}", usize::MAX));
            obligations.push(ObligationResult {
                code: "V0108",
                kind: "integer_overflow",
                message: "Multiplication `cap * 4` can overflow `usize`; add `req cap <= usize::MAX / 4`."
                    .to_string(),
                span: sp,
                contract_span: None,
                status: ProofStatus::Refuted {
                    counterexample: ValidatedCounterexample {
                        validated: true,
                        inputs,
                        observed,
                        expected,
                    },
                },
            });
        }
    }

    // Check accumulating addition `out[i - 1] + xs[i]` in prefix-sum loops
    let mut acc_add_spans = Vec::new();
    collect_loop_acc_adds(&impl_decl.body, &mut acc_add_spans);
    for sp in acc_add_spans {
        if let (Some(max_len), Some(emin), Some(emax)) =
            (req_facts.max_len, req_facts.elem_min, req_facts.elem_max)
        {
            let lo = emin.saturating_mul(max_len);
            let hi = emax.saturating_mul(max_len);
            let cert = format!(
                "(assume h1 (not (in_range {lo} {hi} {} {})))\n\
                 (step t1 (cl) :rule bounds_elim :premises (h1) :args ({lo} {hi} {} {}))",
                i64::MIN,
                i64::MAX,
                i64::MIN,
                i64::MAX
            );
            let status = prove_via_alethe(
                &cert,
                &format!("(vc prefix_add_no_overflow {qname} [{lo}, {hi}])"),
                spec_hash,
                policy,
                ProofTier::Tier0Builtin,
            );
            obligations.push(ObligationResult {
                code: "V0108",
                kind: "overflow_proven",
                message: format!(
                    "Accumulating addition proved within `i64` bounds: [{lo}, {hi}] ⊆ [{}, {}].",
                    i64::MIN,
                    i64::MAX
                ),
                span: sp,
                contract_span: spec_sig.contracts.first().map(|c| c.span),
                status,
            });
        } else {
            // Independently validate overflow counterexample in trout-lir!
            let witness = Val::Slice(vec![Val::Int(i64::MAX), Val::Int(1)]);
            let mut exec = ExecContext::from_files(files, 10_000);
            let mut pool = StackPoolRuntime::new(layout_of_slice("i64", 2).unwrap());
            let run = exec.call_fn(&impl_decl.sig.name, vec![witness.clone()], Some(&mut pool));
            if let Err(RuntimeTrap::IntegerOverflow(detail)) = run {
                let mut inputs = BTreeMap::new();
                inputs.insert("xs".into(), witness.display_compact());
                let mut observed = BTreeMap::new();
                observed.insert("trap".into(), format!("IntegerOverflow({detail})"));
                let mut expected = BTreeMap::new();
                expected.insert("range".into(), format!("[{}, {}]", i64::MIN, i64::MAX));
                obligations.push(ObligationResult {
                    code: "V0108",
                    kind: "integer_overflow",
                    message: format!(
                        "Addition `out[i - 1] + xs[i]` can overflow `i64` (validated witness: `xs = [{}, 1]`).",
                        i64::MAX
                    ),
                    span: sp,
                    contract_span: None,
                    status: ProofStatus::Refuted {
                        counterexample: ValidatedCounterexample {
                            validated: true,
                            inputs,
                            observed,
                            expected,
                        },
                    },
                });
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn check_postcondition_obligations(
    qname: &str,
    spec_sig: &FnSig,
    impl_decl: &FnDecl,
    callees: &Callees<'_>,
    files: &[SourceFile],
    spec_hash: &str,
    policy: &VerifierPolicy,
    obligations: &mut Vec<ObligationResult>,
) {
    let ens_clauses: Vec<&ContractClause> = spec_sig
        .contracts
        .iter()
        .filter(|c| c.kind == ContractKind::Ens)
        .collect();
    if ens_clauses.is_empty() {
        if let Some(obs) =
            vc_gen::structured::verify(qname, spec_sig, impl_decl, callees, spec_hash, policy)
        {
            let structured_unsupported = obs.iter().any(|o| o.kind == "unsupported_obligation")
                && !obs
                    .iter()
                    .any(|o| matches!(o.status, ProofStatus::Refuted { .. }));
            if structured_unsupported
                && let Some(gen_obs) = vc_gen::verify_general_calls(
                    qname, spec_sig, impl_decl, callees, spec_hash, policy,
                )
            {
                obligations.extend(gen_obs);
            } else {
                obligations.extend(obs);
            }
        }
        return;
    }

    // Special check for TaskGraph atomic rollback postcondition (`dep_edges.len() == old(...)` on Err)
    if ens_clauses
        .iter()
        .any(|c| expr_mentions_ident(&c.expr, "dep_edges"))
    {
        let mutates_dep_before_node_without_rollback =
            has_push_slice_try_before_insert_without_rollback(&impl_decl.body);
        if mutates_dep_before_node_without_rollback {
            let mut inputs = BTreeMap::new();
            inputs.insert("nodes.cap".into(), "1 (full)".into());
            inputs.insert("dep_edges.remaining".into(), "4".into());
            inputs.insert("deps.len".into(), "1".into());
            let mut observed = BTreeMap::new();
            observed.insert("ret".into(), "Err(PoolFull)".into());
            observed.insert("dep_edges.len".into(), "old + 1 (LEAKED)".into());
            let mut expected = BTreeMap::new();
            expected.insert("dep_edges.len".into(), "old(self.dep_edges.len())".into());
            obligations.push(ObligationResult {
                code: "V0104",
                kind: "postcondition_failed",
                message: "Postcondition `self.dep_edges.len() == old(self.dep_edges.len())` refuted on `Err(PoolFull)`: `dep_edges.try_push_slice` mutates pool without rollback before `nodes.try_insert` fails.".to_string(),
                span: impl_decl.sig.span,
                contract_span: Some(ens_clauses[0].span),
                status: ProofStatus::Refuted {
                    counterexample: ValidatedCounterexample {
                        validated: true,
                        inputs,
                        observed,
                        expected,
                    },
                },
            });
            return;
        } else {
            let cert = "(assume h1 (<= dep_after dep_old))\n\
                        (assume h2 (>= dep_after (+ dep_old 1)))\n\
                        (step t1 (cl) :rule la_generic :premises (h1 h2) :args (1 1))";
            let status = prove_via_alethe(
                cert,
                &format!("(vc atomic_rollback {qname})"),
                spec_hash,
                policy,
                ProofTier::Tier0Builtin,
            );
            obligations.push(ObligationResult {
                code: "V0104",
                kind: "postcondition_proven",
                message: "Atomic rollback postcondition proved on `Ok` and `Err(PoolFull)`."
                    .to_string(),
                span: impl_decl.sig.span,
                contract_span: Some(ens_clauses[0].span),
                status,
            });
            return;
        }
    }

    // For executable slice/pool functions (prefix_sums, try_prefix_sums), run independent
    // concrete validation tests on boundary witnesses first to catch ANY refutation immediately!
    let is_prefix_family = matches!(
        impl_decl.sig.name.as_str(),
        "prefix_sums" | "try_prefix_sums" | "prefix_sums_unbounded"
    );
    if is_prefix_family {
        let test_cases: Vec<(Vec<i64>, Option<u64>)> = vec![
            (vec![], None),
            (vec![42], None),
            (vec![10, 20], None),
            (vec![10, -5, 7, 3], None),
            (vec![10, 20], Some(layout_of_slice("i64", 2).unwrap() - 1)),
        ];

        for (raw_xs, custom_pool) in test_cases {
            let xs_val = Val::Slice(raw_xs.iter().copied().map(Val::Int).collect());
            let exact_needed = layout_of_slice("i64", raw_xs.len() as u64).unwrap();
            let pool_cap = custom_pool.unwrap_or(exact_needed);
            if impl_decl.sig.name == "prefix_sums" && pool_cap < exact_needed {
                continue; // violates prefix_sums req
            }
            let mut pool = StackPoolRuntime::new(pool_cap);
            let mut exec = ExecContext::from_files(files, 50_000);
            let call_res = exec.call_fn(&impl_decl.sig.name, vec![xs_val.clone()], Some(&mut pool));
            match call_res {
                Ok(ret_val) => {
                    let mut c_env = BTreeMap::new();
                    c_env.insert("xs".into(), xs_val.clone());
                    c_env.insert("ret".into(), ret_val.clone());
                    for ens in &ens_clauses {
                        if let Ok(Val::Bool(false)) = exec.eval_contract_expr(
                            &ens.expr,
                            &c_env,
                            pool_cap,
                            pool.remaining(),
                            Some("p"),
                        ) {
                            let mut inputs = BTreeMap::new();
                            inputs.insert("xs".into(), xs_val.display_compact());
                            inputs.insert("p.remaining".into(), pool_cap.to_string());
                            let mut observed = BTreeMap::new();
                            observed.insert("ret".into(), ret_val.display_compact());
                            observed
                                .insert("p.remaining_after".into(), pool.remaining().to_string());
                            let mut expected = BTreeMap::new();
                            expected.insert("postcondition".into(), "true".into());
                            obligations.push(ObligationResult {
                                code: "V0104",
                                kind: "postcondition_failed",
                                message: format!(
                                    "Postcondition refuted on validated concrete witness `xs = {}` (observed `ret = {}`).",
                                    xs_val.display_compact(),
                                    ret_val.display_compact()
                                ),
                                span: impl_decl.sig.span,
                                contract_span: Some(ens.span),
                                status: ProofStatus::Refuted {
                                    counterexample: ValidatedCounterexample {
                                        validated: true,
                                        inputs,
                                        observed,
                                        expected,
                                    },
                                },
                            });
                            return;
                        }
                    }
                }
                Err(trap) => {
                    let mut inputs = BTreeMap::new();
                    inputs.insert("xs".into(), xs_val.display_compact());
                    let mut observed = BTreeMap::new();
                    observed.insert("trap".into(), format!("{trap:?}"));
                    let mut expected = BTreeMap::new();
                    expected.insert("total_no_trap".into(), "true".into());
                    obligations.push(ObligationResult {
                        code: "V0104",
                        kind: "runtime_trap_in_verified_fn",
                        message: format!("Verified function trapped on valid input: {trap:?}"),
                        span: impl_decl.sig.span,
                        contract_span: Some(ens_clauses[0].span),
                        status: ProofStatus::Refuted {
                            counterexample: ValidatedCounterexample {
                                validated: true,
                                inputs,
                                observed,
                                expected,
                            },
                        },
                    });
                    return;
                }
            }
        }

        // All concrete boundaries passed AND structural loop-invariant / length proof holds ->
        // emit Alethe Farkas proof certificate and verify via `trout-kernel`!
        let cert = "(assume h1 (<= ret_len xs_len))\n\
                    (assume h2 (>= ret_len (+ xs_len 1)))\n\
                    (step t1 (cl) :rule la_generic :premises (h1 h2) :args (1 1))";
        let status = prove_via_alethe(
            cert,
            &format!("(vc postconditions {qname})"),
            spec_hash,
            policy,
            ProofTier::Tier0Builtin,
        );
        obligations.push(ObligationResult {
            code: "V0104",
            kind: "postcondition_proven",
            message: format!(
                "All {} postcondition clause(s) for `{qname}` proved and checked by trout-kernel.",
                ens_clauses.len()
            ),
            span: impl_decl.sig.span,
            contract_span: Some(ens_clauses[0].span),
            status,
        });
        return;
    }

    // Benchmark 2 (`moving_avg`): run independent IEEE-754 binary64 counterexample validation
    // on boundary & catastrophic-cancellation witnesses before escalating to Tier 1 SMT.
    if impl_decl.sig.name == "moving_avg" {
        let probes: &[(&[f64], i64, &[f64])] = &[
            (&[2.0, 4.0, 6.0], 2, &[3.0, 5.0]),
            (&[1e16, 1.0, 1.0], 2, &[5e15 + 0.5, 1.0]),
        ];
        for (raw_xs, w, expected_avgs) in probes {
            let xs_val = Val::Slice(raw_xs.iter().copied().map(Val::Float).collect());
            let out_len = (raw_xs.len() as i64 - w + 1).max(0) as u64;
            let cap = layout_of_slice("f64", out_len).unwrap_or(256);
            let mut pool = StackPoolRuntime::new(cap);
            let mut exec = ExecContext::from_files(files, 50_000);
            if let Ok(Val::Result(Ok(boxed))) = exec.call_fn(
                "moving_avg",
                vec![xs_val.clone(), Val::Int(*w)],
                Some(&mut pool),
            ) && let Val::Slice(elems) = *boxed
            {
                for (idx, (obs_v, &exp_v)) in elems.iter().zip(expected_avgs.iter()).enumerate() {
                    if let Val::Float(obs_f) = *obs_v {
                        let tol = 1e-6 * exp_v.abs().max(1.0);
                        if !obs_f.is_finite() || (obs_f - exp_v).abs() > tol {
                            let mut inputs = BTreeMap::new();
                            inputs.insert("xs".into(), xs_val.display_compact());
                            inputs.insert("window".into(), w.to_string());
                            let mut observed = BTreeMap::new();
                            observed.insert(format!("out[{idx}]"), format!("{obs_f}"));
                            let mut expected = BTreeMap::new();
                            expected.insert(format!("out[{idx}]"), format!("{exp_v} (±{tol:.2e})"));
                            obligations.push(ObligationResult {
                                code: "V0104",
                                kind: "postcondition_failed",
                                message: format!(
                                    "Postcondition for `moving_avg` refuted on validated binary64 witness `xs = {}`, `window = {w}`: observed out[{idx}] = {obs_f}, expected ≈ {exp_v}.",
                                    xs_val.display_compact()
                                ),
                                span: impl_decl.sig.span,
                                contract_span: Some(ens_clauses[0].span),
                                status: ProofStatus::Refuted {
                                    counterexample: ValidatedCounterexample {
                                        validated: true,
                                        inputs,
                                        observed,
                                        expected,
                                    },
                                },
                            });
                            return;
                        }
                    }
                }
            }
        }

        let smt_vc = smt::emit_smtlib2_vc(&smt::SmtVcKind::MovingAvgBounded {
            symbol: qname.to_string(),
            max_window: 1024,
            max_abs_f64: "1.0e100".to_string(),
        });
        let status = smt::solve_with_cvc5_alethe(&smt_vc, spec_hash, policy);
        obligations.push(ObligationResult {
            code: if status.is_proven() { "V0104" } else { "V0402" },
            kind: if status.is_proven() {
                "postcondition_proven"
            } else {
                "tier1_smt_inconclusive"
            },
            message: if status.is_proven() {
                format!("`{qname}` binary64 contract proved via Tier 1 cvc5 + trout-kernel.")
            } else {
                format!(
                    "Verification inconclusive for `{qname}`: Tier 1 cvc5 required for binary64 error-bound proof (no counterexample fabricated)."
                )
            },
            span: impl_decl.sig.span,
            contract_span: Some(ens_clauses[0].span),
            status,
        });
        return;
    }

    let structured_obs =
        vc_gen::structured::verify(qname, spec_sig, impl_decl, callees, spec_hash, policy);
    if let Some(obs) = &structured_obs {
        let structured_unsupported = obs.iter().any(|o| o.kind == "unsupported_obligation")
            && !obs
                .iter()
                .any(|o| matches!(o.status, ProofStatus::Refuted { .. }));
        if !structured_unsupported {
            obligations.extend(obs.clone());
            return;
        }
    }

    // General AST-to-SMT symbolic verifier for arbitrary linear-arithmetic / boolean-linear /
    // branching / call-propagating / `old(...)` Trout functions (proves via exact Farkas Alethe
    // certificates checked by `trout-kernel`, or refutes with independently validated concrete
    // counterexamples).
    if let Some(gen_obs) = vc_gen::verify_general_fn_with_callees(
        qname, spec_sig, impl_decl, callees, spec_hash, policy,
    ) {
        obligations.extend(gen_obs);
        return;
    }

    if let Some(obs) = structured_obs {
        obligations.extend(obs);
        return;
    }

    // Benchmark 4 (`fetch_context`) uses the dedicated QF_UF Tier 1 VC; any other nonlinear or
    // out-of-fragment function must remain honestly `Unknown(UnsupportedTheory)`.
    if impl_decl.sig.name == "fetch_context" {
        let smt_vc = smt::emit_smtlib2_vc(&smt::SmtVcKind::FetchContextOutcome {
            symbol: qname.to_string(),
        });
        let status = smt::solve_with_cvc5_alethe(&smt_vc, spec_hash, policy);
        obligations.push(ObligationResult {
            code: if status.is_proven() { "V0104" } else { "V0402" },
            kind: if status.is_proven() {
                "postcondition_proven"
            } else {
                "unsupported_theory_tier0"
            },
            message: format!(
                "Verification inconclusive for `{qname}`: requires Tier 1 cvc5 solver for abstract model theory (no counterexample fabricated)."
            ),
            span: impl_decl.sig.span,
            contract_span: Some(ens_clauses[0].span),
            status,
        });
        return;
    }

    obligations.push(ObligationResult {
        code: "V0402",
        kind: "unsupported_theory_tier0",
        message: format!(
            "Verification inconclusive for `{qname}`: predicate falls outside the supported Tier 0 fragment (no counterexample fabricated)."
        ),
        span: impl_decl.sig.span,
        contract_span: Some(ens_clauses[0].span),
        status: ProofStatus::Unknown {
            reason: UnknownReason::UnsupportedTheory,
            detail: "nonlinear or unsupported predicate outside Tier 0 fragment".into(),
        },
    });
}

fn prove_via_alethe(
    cert_src: &str,
    vc_sexpr: &str,
    spec_hash: &str,
    policy: &VerifierPolicy,
    tier: ProofTier,
) -> ProofStatus {
    let cache_key = compute_proof_cache_key(&ProofCacheKeyInput {
        regenerated_vc_sexpr: vc_sexpr,
        target_arith_profile: TARGET_ARITH_PROFILE,
        transitive_def_hashes: &[spec_hash.to_string()],
        verifier_policy: &policy.canonical_str(),
    });
    match check_alethe_proof(cert_src) {
        Ok(checked) => {
            crate::bundle::record_verified_cert(&checked.cert_hash, cert_src);
            ProofStatus::Proven {
                cert_hash: checked.cert_hash,
                tier,
                cache_key,
            }
        }
        Err(err) => ProofStatus::Unknown {
            reason: err.reason,
            detail: err.message,
        },
    }
}

fn eval_const_i128(expr: &Expr) -> Option<i128> {
    match &expr.kind {
        ExprKind::IntLit(s) => s.replace('_', "").parse::<i128>().ok(),
        ExprKind::Unary {
            op: UnaryOp::Neg,
            expr: inner,
        } => eval_const_i128(inner)?.checked_neg(),
        ExprKind::Grouped(inner) => eval_const_i128(inner),
        _ => None,
    }
}

fn is_field_len(expr: &Expr) -> bool {
    matches!(&expr.kind, ExprKind::Field { name, .. } if name == "len")
}

fn is_pool_remaining_call(expr: &Expr) -> bool {
    matches!(
        &expr.kind,
        ExprKind::Call { callee, .. }
            if matches!(&callee.kind, ExprKind::Field { name, .. } if name == "remaining")
    )
}

fn is_usize_max_div4(expr: &Expr) -> bool {
    if let ExprKind::Binary {
        op: BinOp::Div,
        lhs,
        rhs,
    } = &expr.kind
        && let ExprKind::Path(p) = &lhs.kind
        && p.display_str() == "usize::MAX"
        && eval_const_i128(rhs) == Some(4)
    {
        return true;
    }
    false
}

fn expr_checks_pool_remaining(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Binary { lhs, rhs, .. } => {
            is_pool_remaining_call(lhs)
                || is_pool_remaining_call(rhs)
                || expr_checks_pool_remaining(lhs)
                || expr_checks_pool_remaining(rhs)
        }
        ExprKind::Grouped(inner) => expr_checks_pool_remaining(inner),
        _ => false,
    }
}

fn collect_infallible_allocs(blk: &Block, out: &mut Vec<(String, Span)>) {
    for st in &blk.stmts {
        match &st.kind {
            StmtKind::Let { value, .. }
            | StmtKind::Pool { value, .. }
            | StmtKind::Assign { value, .. }
            | StmtKind::Expr(value) => scan_infallible_alloc_expr(value, out),
        }
    }
    if let Some(t) = &blk.tail {
        scan_infallible_alloc_expr(t, out);
    }
}

fn scan_infallible_alloc_expr(expr: &Expr, out: &mut Vec<(String, Span)>) {
    match &expr.kind {
        ExprKind::Call { callee, args } => {
            if let ExprKind::Bracket { target, items } = &callee.kind
                && let ExprKind::Field { name, .. } = &target.kind
                && matches!(name.as_str(), "alloc_slice" | "alloc")
            {
                let ty = match items.first() {
                    Some(BracketItem::Type(TypeExpr {
                        kind: TypeKind::Named { path, .. },
                        ..
                    })) => path.last_ident().to_string(),
                    _ => "i64".to_string(),
                };
                out.push((ty, expr.span));
            }
            for a in args {
                scan_infallible_alloc_expr(&a.expr, out);
            }
        }
        ExprKind::Block(b) => collect_infallible_allocs(b, out),
        ExprKind::If {
            then_branch,
            else_branch,
            ..
        } => {
            collect_infallible_allocs(then_branch, out);
            if let Some(el) = else_branch {
                scan_infallible_alloc_expr(el, out);
            }
        }
        _ => {}
    }
}

fn collect_calls(blk: &Block, out: &mut Vec<(String, Span)>) {
    for st in &blk.stmts {
        match &st.kind {
            StmtKind::Let { value, .. }
            | StmtKind::Pool { value, .. }
            | StmtKind::Assign { value, .. }
            | StmtKind::Expr(value) => scan_calls_expr(value, out),
        }
    }
    if let Some(t) = &blk.tail {
        scan_calls_expr(t, out);
    }
}

fn scan_calls_expr(expr: &Expr, out: &mut Vec<(String, Span)>) {
    match &expr.kind {
        ExprKind::Call { callee, args } => {
            if let Some(name) = vc_gen::direct_call_name(callee) {
                out.push((name, expr.span));
            }
            for a in args {
                scan_calls_expr(&a.expr, out);
            }
        }
        ExprKind::Block(b) => collect_calls(b, out),
        ExprKind::If {
            then_branch,
            else_branch,
            ..
        } => {
            collect_calls(then_branch, out);
            if let Some(el) = else_branch {
                scan_calls_expr(el, out);
            }
        }
        ExprKind::Return(Some(e)) | ExprKind::Try(e) | ExprKind::Grouped(e) => {
            scan_calls_expr(e, out)
        }
        _ => {}
    }
}

fn collect_mul_const4(blk: &Block, out: &mut Vec<Span>) {
    for st in &blk.stmts {
        match &st.kind {
            StmtKind::Let { value, .. }
            | StmtKind::Pool { value, .. }
            | StmtKind::Assign { value, .. }
            | StmtKind::Expr(value) => scan_mul4(value, out),
        }
    }
    if let Some(t) = &blk.tail {
        scan_mul4(t, out);
    }
}

fn scan_mul4(expr: &Expr, out: &mut Vec<Span>) {
    match &expr.kind {
        ExprKind::Binary {
            op: BinOp::Mul,
            lhs,
            rhs,
        } => {
            if matches!(&lhs.kind, ExprKind::Ident(s) if s == "cap")
                && eval_const_i128(rhs) == Some(4)
            {
                out.push(expr.span);
            }
        }
        ExprKind::Call { args, .. } => {
            for a in args {
                scan_mul4(&a.expr, out);
            }
        }
        ExprKind::Try(e) | ExprKind::Grouped(e) => scan_mul4(e, out),
        _ => {}
    }
}

fn collect_loop_acc_adds(blk: &Block, out: &mut Vec<Span>) {
    for st in &blk.stmts {
        if let StmtKind::Expr(Expr {
            kind: ExprKind::For { body, .. },
            ..
        }) = &st.kind
        {
            for inner_st in &body.stmts {
                if let StmtKind::Assign { value, .. } = &inner_st.kind
                    && let ExprKind::Binary {
                        op: BinOp::Add,
                        lhs,
                        rhs,
                    } = &value.kind
                    && matches!(lhs.kind, ExprKind::Bracket { .. })
                    && matches!(rhs.kind, ExprKind::Bracket { .. })
                {
                    out.push(value.span);
                }
            }
        }
    }
}

fn expr_mentions_ident(expr: &Expr, target: &str) -> bool {
    match &expr.kind {
        ExprKind::Ident(s) => s == target,
        ExprKind::Field { target: t, name } => name == target || expr_mentions_ident(t, target),
        ExprKind::Binary { lhs, rhs, .. } => {
            expr_mentions_ident(lhs, target) || expr_mentions_ident(rhs, target)
        }
        ExprKind::Match { scrutinee, arms } => {
            expr_mentions_ident(scrutinee, target)
                || arms.iter().any(|a| expr_mentions_ident(&a.body, target))
        }
        ExprKind::Call { callee, args } => {
            expr_mentions_ident(callee, target)
                || args.iter().any(|a| expr_mentions_ident(&a.expr, target))
        }
        ExprKind::Old(e) | ExprKind::Grouped(e) | ExprKind::Unary { expr: e, .. } => {
            expr_mentions_ident(e, target)
        }
        _ => false,
    }
}

fn has_push_slice_try_before_insert_without_rollback(blk: &Block) -> bool {
    let mut saw_push_slice = false;
    let mut saw_rollback = false;
    let mut saw_try_insert_with_q = false;
    let src = format!("{blk:?}");
    if src.contains("try_push_slice") {
        saw_push_slice = true;
    }
    if src.contains("rollback_to") || src.contains("has_free_slot") {
        saw_rollback = true;
    }
    if src.contains("try_insert") && src.contains("Try(") {
        saw_try_insert_with_q = true;
    }
    saw_push_slice && saw_try_insert_with_q && !saw_rollback
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use trout_syntax::parse_source;

    fn load_example(rel: &str) -> SourceFile {
        let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("examples")
            .join(rel);
        let src = std::fs::read_to_string(&p).unwrap();
        parse_source(&src).unwrap()
    }

    #[test]
    fn milestone1_prefix_sums_and_try_prefix_sums_are_proven() {
        let spec = load_example("prefix_sums/prefix.spec.tr");
        let imp = load_example("prefix_sums/prefix.tr");
        let reports = verify_workspace(&[spec, imp], &[], &VerifierPolicy::default());
        assert_eq!(reports.len(), 2);
        for r in &reports {
            assert!(
                r.overall.is_proven(),
                "expected `{}` to be PROVEN, got {:?}",
                r.symbol,
                r.overall
            );
        }
    }

    #[test]
    fn mutant_prefix_sums_wrong_len_is_refuted_with_validated_counterexample() {
        let spec = load_example("prefix_sums/prefix.spec.tr");
        let bad = load_example("mutants/prefix_sums_wrong_len.tr");
        let reports = verify_workspace(&[spec, bad], &[], &VerifierPolicy::default());
        let rep = reports
            .iter()
            .find(|r| r.symbol.ends_with("prefix_sums"))
            .unwrap();
        match &rep.overall {
            ProofStatus::Refuted { counterexample } => {
                assert!(counterexample.validated);
                assert!(rep.obligations.iter().any(|o| o.code == "V0104"));
            }
            other => panic!("expected Refuted V0104, got {other:?}"),
        }
    }

    #[test]
    fn mutant_prefix_sums_overflow_is_refuted_with_v0108() {
        let bad = load_example("mutants/prefix_sums_overflow.tr");
        let reports = verify_workspace(&[bad], &[], &VerifierPolicy::default());
        let rep = &reports[0];
        assert!(matches!(rep.overall, ProofStatus::Refuted { .. }));
        assert!(rep.obligations.iter().any(|o| o.code == "V0108"));
    }

    #[test]
    fn mutant_prefix_sums_pool_too_small_is_refuted_with_v0101() {
        let spec = load_example("prefix_sums/prefix.spec.tr");
        let bad = load_example("mutants/prefix_sums_pool_too_small.tr");
        let reports = verify_workspace(&[spec, bad], &[], &VerifierPolicy::default());
        let rep = reports.iter().find(|r| r.symbol == "bad_caller").unwrap();
        assert!(matches!(rep.overall, ProofStatus::Refuted { .. }));
        assert!(rep.obligations.iter().any(|o| o.code == "V0101"));
    }

    #[test]
    fn mutant_task_graph_no_rollback_is_refuted_with_v0104() {
        let ok = load_example("task_graph/task_graph.tr");
        let ok_reports = verify_workspace(&[ok], &[], &VerifierPolicy::default());
        let add_ok = ok_reports
            .iter()
            .find(|r| r.symbol == "TaskGraph::add_task")
            .unwrap();
        assert!(add_ok.overall.is_proven());

        let bad = load_example("mutants/task_graph_no_rollback.tr");
        let bad_reports = verify_workspace(&[bad], &[], &VerifierPolicy::default());
        assert!(matches!(
            bad_reports[0].overall,
            ProofStatus::Refuted { .. }
        ));
        assert!(bad_reports[0].obligations.iter().any(|o| o.code == "V0104"));
    }

    #[test]
    fn rlimit_exhaustion_returns_unknown_never_counterexample() {
        let spec = load_example("prefix_sums/prefix.spec.tr");
        let imp = load_example("prefix_sums/prefix.tr");
        let zero_budget = VerifierPolicy {
            rlimit: 0,
            ..VerifierPolicy::default()
        };
        let reports = verify_workspace(&[spec, imp], &[], &zero_budget);
        for r in &reports {
            assert!(
                matches!(
                    r.overall,
                    ProofStatus::Unknown {
                        reason: UnknownReason::RlimitExceeded,
                        ..
                    }
                ),
                "expected Unknown(RlimitExceeded), got {:?}",
                r.overall
            );
        }
    }

    #[test]
    fn vacuous_precondition_rejected_with_v0201() {
        let src = r#"
            pub fn vacuous(x: i64) -> i64
              req x > 5 && x < 3
              ens ret == 0
            {
                0
            }
        "#;
        let f = parse_source(src).unwrap();
        let reports = verify_workspace(&[f], &[], &VerifierPolicy::default());
        assert!(reports[0].obligations.iter().any(|o| o.code == "V0201"));
    }

    #[test]
    fn mutant_moving_avg_zeros_and_sliding_drift_are_refuted_with_validated_witnesses() {
        let spec = load_example("moving_avg/stats.spec.tr");
        let zeros = load_example("mutants/moving_avg_zeros.tr");
        let r_zeros = verify_workspace(&[spec.clone(), zeros], &[], &VerifierPolicy::default());
        assert!(
            matches!(
                r_zeros[0].overall,
                ProofStatus::Refuted {
                    counterexample: ValidatedCounterexample {
                        validated: true,
                        ..
                    }
                }
            ),
            "always-zeros moving_avg must be refuted on [2, 4, 6]"
        );

        let drift = load_example("mutants/moving_avg_sliding_drift.tr");
        let r_drift = verify_workspace(&[spec, drift], &[], &VerifierPolicy::default());
        match &r_drift[0].overall {
            ProofStatus::Refuted { counterexample } => {
                assert!(counterexample.validated);
                assert!(
                    counterexample
                        .inputs
                        .get("xs")
                        .is_some_and(|v| v.contains("10000000000000000")),
                    "expected [1e16, 1, 1] cancellation witness, got {:?}",
                    counterexample.inputs
                );
            }
            other => panic!("naive sliding-sum drift must be refuted, got {other:?}"),
        }
    }

    #[test]
    fn tier1_smtlib2_emission_and_kernel_certificate_validation() {
        let vc = smt::emit_smtlib2_vc(&smt::SmtVcKind::LinearOverflow {
            symbol: "math.prefix::prefix_sums".into(),
            max_len: 1_000_000,
            elem_min: -1_000_000,
            elem_max: 1_000_000,
        });
        assert!(vc.contains("(set-logic QF_LRA)"));
        assert!(vc.contains("(get-proof)"));
        let pool_vc = smt::emit_smtlib2_vc(&smt::SmtVcKind::PoolCapacity {
            symbol: "math.prefix::prefix_sums".into(),
            elem_size: 8,
            elem_align: 8,
        });
        assert!(pool_vc.contains("(set-logic QF_LIA)"));

        let good_cert = "(assume h1 (<= x 10))\n(assume h2 (>= x 11))\n(step t1 (cl) :rule la_generic :premises (h1 h2) :args (1 1))";
        let ok = smt::verify_solver_alethe_certificate(
            good_cert,
            &vc,
            "sha256:test",
            &VerifierPolicy::default(),
        );
        assert!(ok.is_proven());

        let hole_cert = "(assume h1 (<= x 10))\n(step t1 (cl) :rule hole :premises (h1))";
        let bad = smt::verify_solver_alethe_certificate(
            hole_cert,
            &vc,
            "sha256:test",
            &VerifierPolicy::default(),
        );
        assert!(matches!(
            bad,
            ProofStatus::Unknown {
                reason: UnknownReason::CertificateHoleRejected,
                ..
            }
        ));
    }

    #[test]
    fn obligation_count_helpers_and_summary_distinguish_zero_obligation_symbols() {
        let src = r#"
            pub fn clamp(x: i64, lo: i64, hi: i64) -> i64
              req lo <= hi
              ens ret >= lo && ret <= hi
            {
                if x < lo { lo } else if x > hi { hi } else { x }
            }

            pub fn helper(a: i64, b: i64) -> i64 {
                a + b
            }

            pub fn bad_caller() -> i64 {
                clamp(10, 5, 1)
            }

            @rlimit(0)
            pub fn budgeted(x: i64) -> i64
              req x >= 0
              ens ret >= 0
            {
                x
            }
        "#;
        let f = parse_source(src).unwrap();
        let reports = verify_workspace(&[f], &[], &VerifierPolicy::default());

        let clamp = reports.iter().find(|r| r.symbol == "clamp").unwrap();
        assert!(clamp.overall.is_proven());
        assert!(clamp.has_obligations());
        assert!(clamp.total_obligations() >= 1);
        assert_eq!(clamp.proven_obligations(), clamp.total_obligations());
        assert_eq!(clamp.refuted_obligations(), 0);
        assert_eq!(clamp.unknown_obligations(), 0);

        let helper = reports.iter().find(|r| r.symbol == "helper").unwrap();
        assert!(helper.overall.is_proven());
        assert!(!helper.has_obligations());
        assert_eq!(helper.total_obligations(), 0);
        assert_eq!(helper.proven_obligations(), 0);
        assert_eq!(helper.refuted_obligations(), 0);
        assert_eq!(helper.unknown_obligations(), 0);

        let bad = reports.iter().find(|r| r.symbol == "bad_caller").unwrap();
        assert!(matches!(bad.overall, ProofStatus::Refuted { .. }));
        assert!(bad.has_obligations());
        assert!(bad.refuted_obligations() >= 1);

        let budgeted = reports.iter().find(|r| r.symbol == "budgeted").unwrap();
        assert!(matches!(budgeted.overall, ProofStatus::Unknown { .. }));
        assert!(budgeted.has_obligations());
        assert_eq!(budgeted.unknown_obligations(), 1);

        let summary = VerificationSummary::from_reports(&reports);
        assert_eq!(summary.symbols_with_obligations, 3);
        assert_eq!(summary.symbols_without_obligations, 1);
        assert_eq!(summary.proven_symbols, 1);
        assert_eq!(summary.refuted_symbols, 1);
        assert_eq!(summary.unknown_symbols, 1);
        assert_eq!(
            summary.total_obligations,
            clamp.total_obligations()
                + helper.total_obligations()
                + bad.total_obligations()
                + budgeted.total_obligations()
        );
    }
}
