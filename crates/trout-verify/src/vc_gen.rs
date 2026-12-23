//! General AST-to-SMT Symbolic Verification Condition Extractor & Exact Farkas Prover (`trout-verify::vc_gen`).
//!
//! Automatically translates arbitrary linear-arithmetic Trout functions with `req`, `ens`,
//! `old(...)`, `let`, `mut` assignments, struct field updates (`self.balance += amt`),
//! `if`/`else if`/`else` branches, and early `return` into:
//! 1. Exact symbolic path conditions & return expressions (`LinExpr`, `LinIneq`, DNF formulas).
//! 2. Tier 0 exact rational Fourier-Motzkin solver with Farkas weight tracking that emits
//!    hole-free Alethe `la_generic` certificates independently checked by `trout-kernel`.
//! 3. Concrete back-substitution counterexample synthesis independently validated by executing
//!    the Trout function's `req`, body, and `ens` on concrete integer inputs (zero spurious
//!    counterexamples, Spec v0.1 §8.1).
//! 4. Canonical monic `QF_LRA` SMT-LIB2 VC emission for live `cvc5 1.3.2` -> `Tier1AletheKernel`
//!    verification.

pub(crate) mod structured;

use crate::ObligationResult;
use crate::smt::{cvc5_available, solve_with_cvc5_alethe};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use trout_check::{TARGET_ARITH_PROFILE, VerifierPolicy};
use trout_kernel::{
    ProofCacheKeyInput, ProofStatus, ProofTier, UnknownReason, ValidatedCounterexample,
    check_alethe_proof, compute_proof_cache_key,
};
use trout_syntax::ast::*;
use trout_syntax::span::Span;

const MAX_PATHS: usize = 32;
const MAX_DNF_CLAUSES: usize = 16;
const MAX_FM_VARS: usize = 12;
const MAX_FM_ROWS: usize = 256;

/// Exact reduced rational (`den > 0`) using overflow-checked `i128` arithmetic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rat {
    num: i128,
    den: i128,
}

impl Rat {
    const ZERO: Self = Self { num: 0, den: 1 };
    const ONE: Self = Self { num: 1, den: 1 };

    fn from_int(n: i128) -> Self {
        Self { num: n, den: 1 }
    }

    fn new(mut num: i128, mut den: i128) -> Option<Self> {
        if den == 0 {
            return None;
        }
        if den < 0 {
            num = num.checked_neg()?;
            den = den.checked_neg()?;
        }
        if num == 0 {
            return Some(Self::ZERO);
        }
        let g = gcd_u128(num.unsigned_abs(), den.unsigned_abs()) as i128;
        Some(Self {
            num: num / g,
            den: den / g,
        })
    }

    fn neg(self) -> Option<Self> {
        Some(Self {
            num: self.num.checked_neg()?,
            den: self.den,
        })
    }

    fn add(self, rhs: Self) -> Option<Self> {
        let g = gcd_u128(self.den.unsigned_abs(), rhs.den.unsigned_abs()) as i128;
        let a = self.num.checked_mul(rhs.den / g)?;
        let b = rhs.num.checked_mul(self.den / g)?;
        let num = a.checked_add(b)?;
        let den = self.den.checked_mul(rhs.den / g)?;
        Self::new(num, den)
    }

    fn sub(self, rhs: Self) -> Option<Self> {
        self.add(rhs.neg()?)
    }

    fn mul(self, rhs: Self) -> Option<Self> {
        if self.num == 0 || rhs.num == 0 {
            return Some(Self::ZERO);
        }
        let g1 = gcd_u128(self.num.unsigned_abs(), rhs.den.unsigned_abs()) as i128;
        let g2 = gcd_u128(rhs.num.unsigned_abs(), self.den.unsigned_abs()) as i128;
        let num = (self.num / g1).checked_mul(rhs.num / g2)?;
        let den = (self.den / g2).checked_mul(rhs.den / g1)?;
        Self::new(num, den)
    }

    fn div(self, rhs: Self) -> Option<Self> {
        if rhs.num == 0 {
            return None;
        }
        let inv = Self::new(rhs.den, rhs.num)?;
        self.mul(inv)
    }

    fn is_zero(self) -> bool {
        self.num == 0
    }
    fn is_pos(self) -> bool {
        self.num > 0
    }
    fn is_neg(self) -> bool {
        self.num < 0
    }

    fn cmp_rat(self, other: Self) -> Option<Ordering> {
        let diff = self.sub(other)?;
        Some(diff.num.cmp(&0))
    }

    fn floor_i128(self) -> i128 {
        if self.num >= 0 {
            self.num / self.den
        } else {
            -((-self.num + self.den - 1) / self.den)
        }
    }

    fn ceil_i128(self) -> i128 {
        if self.num >= 0 {
            (self.num + self.den - 1) / self.den
        } else {
            -((-self.num) / self.den)
        }
    }

    fn to_alethe(self) -> String {
        if self.den == 1 {
            if self.num < 0 {
                format!("(- {})", self.num.unsigned_abs())
            } else {
                self.num.to_string()
            }
        } else if self.num < 0 {
            format!("(- (/ {} {}))", self.num.unsigned_abs(), self.den)
        } else {
            format!("(/ {} {})", self.num, self.den)
        }
    }

    fn to_smt_real(self) -> String {
        if self.den == 1 {
            if self.num < 0 {
                format!("(- {})", self.num.unsigned_abs())
            } else {
                self.num.to_string()
            }
        } else if self.num < 0 {
            format!("(/ (- {}) {})", self.num.unsigned_abs(), self.den)
        } else {
            format!("(/ {} {})", self.num, self.den)
        }
    }
}

fn gcd_u128(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a.max(1)
}

/// Exact rational linear expression: `sum(terms[v] * v) + constant`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LinExpr {
    terms: BTreeMap<String, Rat>,
    constant: Rat,
}

impl LinExpr {
    fn from_const(n: i128) -> Self {
        Self {
            terms: BTreeMap::new(),
            constant: Rat::from_int(n),
        }
    }

    fn from_var(name: impl Into<String>) -> Self {
        let mut terms = BTreeMap::new();
        terms.insert(name.into(), Rat::ONE);
        Self {
            terms,
            constant: Rat::ZERO,
        }
    }

    fn as_const(&self) -> Option<Rat> {
        if self.terms.is_empty() {
            Some(self.constant)
        } else {
            None
        }
    }

    fn add(&self, rhs: &Self) -> Option<Self> {
        let mut terms = self.terms.clone();
        for (v, c) in &rhs.terms {
            let cur = terms.get(v).copied().unwrap_or(Rat::ZERO);
            let sum = cur.add(*c)?;
            if sum.is_zero() {
                terms.remove(v);
            } else {
                terms.insert(v.clone(), sum);
            }
        }
        Some(Self {
            terms,
            constant: self.constant.add(rhs.constant)?,
        })
    }

    fn neg(&self) -> Option<Self> {
        let mut terms = BTreeMap::new();
        for (v, c) in &self.terms {
            terms.insert(v.clone(), c.neg()?);
        }
        Some(Self {
            terms,
            constant: self.constant.neg()?,
        })
    }

    fn sub(&self, rhs: &Self) -> Option<Self> {
        self.add(&rhs.neg()?)
    }

    fn scale(&self, factor: Rat) -> Option<Self> {
        if factor.is_zero() {
            return Some(Self::from_const(0));
        }
        let mut terms = BTreeMap::new();
        for (v, c) in &self.terms {
            let sc = c.mul(factor)?;
            if !sc.is_zero() {
                terms.insert(v.clone(), sc);
            }
        }
        Some(Self {
            terms,
            constant: self.constant.mul(factor)?,
        })
    }

    fn mul(&self, rhs: &Self) -> Option<Self> {
        if let Some(c) = self.as_const() {
            rhs.scale(c)
        } else if let Some(c) = rhs.as_const() {
            self.scale(c)
        } else {
            None // nonlinear
        }
    }

    fn to_alethe_lhs(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        for (v, c) in &self.terms {
            if *c == Rat::ONE {
                parts.push(v.clone());
            } else {
                parts.push(format!("(* {} {v})", c.to_alethe()));
            }
        }
        if !self.constant.is_zero() || parts.is_empty() {
            parts.push(self.constant.to_alethe());
        }
        if parts.len() == 1 {
            parts.into_iter().next().unwrap()
        } else {
            format!("(+ {})", parts.join(" "))
        }
    }
}

/// Linear inequality in canonical `lhs <= 0` (`!strict`) or `lhs < 0` (`strict`) form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LinIneq {
    lhs: LinExpr,
    strict: bool,
}

impl LinIneq {
    fn le(a: &LinExpr, b: &LinExpr) -> Option<Self> {
        Some(Self {
            lhs: a.sub(b)?,
            strict: false,
        })
    }

    fn lt(a: &LinExpr, b: &LinExpr) -> Option<Self> {
        Some(Self {
            lhs: a.sub(b)?,
            strict: true,
        })
    }

    fn to_alethe(&self) -> String {
        let op = if self.strict { "<" } else { "<=" };
        format!("({op} {} 0)", self.lhs.to_alethe_lhs())
    }
}

/// Outcome of exact rational Fourier-Motzkin elimination with Farkas witness tracking.
#[derive(Debug)]
enum FmResult {
    /// Proved unsatisfiable with exact non-negative Farkas multipliers `weights[i]` per input atom.
    Unsat(Vec<Rat>),
    /// Satisfiable with concrete rational assignment (rounded/searched to integers during validation).
    Sat(BTreeMap<String, Rat>),
    /// Exceeded row/variable cap (never claims proven or refuted).
    Inconclusive,
}

#[derive(Debug, Clone)]
struct FmRow {
    coeffs: BTreeMap<String, Rat>,
    const_lhs: Rat,
    strict: bool,
    weights: Vec<Rat>,
}

fn solve_fourier_motzkin(ineqs: &[LinIneq]) -> FmResult {
    let m = ineqs.len();
    let mut rows: Vec<FmRow> = Vec::with_capacity(m);
    let mut all_vars: BTreeSet<String> = BTreeSet::new();

    for (idx, ineq) in ineqs.iter().enumerate() {
        let mut weights = vec![Rat::ZERO; m];
        weights[idx] = Rat::ONE;
        if ineq.lhs.terms.is_empty() {
            let k = ineq.lhs.constant;
            if k.is_pos() || (ineq.strict && !k.is_neg()) {
                return FmResult::Unsat(weights);
            }
            continue; // tautology `k <= 0` or `k < 0`
        }
        for v in ineq.lhs.terms.keys() {
            all_vars.insert(v.clone());
        }
        rows.push(FmRow {
            coeffs: ineq.lhs.terms.clone(),
            const_lhs: ineq.lhs.constant,
            strict: ineq.strict,
            weights,
        });
    }

    if all_vars.len() > MAX_FM_VARS {
        return FmResult::Inconclusive;
    }

    let var_order: Vec<String> = all_vars.into_iter().collect();
    let mut history: Vec<(String, Vec<FmRow>)> = Vec::with_capacity(var_order.len());

    for var in &var_order {
        history.push((var.clone(), rows.clone()));
        let mut pos = Vec::new();
        let mut neg = Vec::new();
        let mut zero = Vec::new();

        for r in rows {
            match r.coeffs.get(var).copied() {
                Some(c) if c.is_pos() => pos.push(r),
                Some(c) if c.is_neg() => neg.push(r),
                _ => zero.push(r),
            }
        }

        let mut next_rows = zero;
        for p in &pos {
            let cp = p.coeffs[var];
            for n in &neg {
                let Some(cn) = n.coeffs[var].neg() else {
                    return FmResult::Inconclusive;
                };
                // Combine: cn * p + cp * n (eliminates `var` with positive multipliers!)
                let mut coeffs = BTreeMap::new();
                for (k, v) in &p.coeffs {
                    if k == var {
                        continue;
                    }
                    let Some(sv) = v.mul(cn) else {
                        return FmResult::Inconclusive;
                    };
                    if !sv.is_zero() {
                        coeffs.insert(k.clone(), sv);
                    }
                }
                for (k, v) in &n.coeffs {
                    if k == var {
                        continue;
                    }
                    let Some(sv) = v.mul(cp) else {
                        return FmResult::Inconclusive;
                    };
                    let cur = coeffs.get(k).copied().unwrap_or(Rat::ZERO);
                    let Some(sum) = cur.add(sv) else {
                        return FmResult::Inconclusive;
                    };
                    if sum.is_zero() {
                        coeffs.remove(k);
                    } else {
                        coeffs.insert(k.clone(), sum);
                    }
                }
                let Some(p_c) = p.const_lhs.mul(cn) else {
                    return FmResult::Inconclusive;
                };
                let Some(n_c) = n.const_lhs.mul(cp) else {
                    return FmResult::Inconclusive;
                };
                let Some(const_lhs) = p_c.add(n_c) else {
                    return FmResult::Inconclusive;
                };
                let strict = p.strict || n.strict;

                let mut weights = Vec::with_capacity(m);
                for i in 0..m {
                    let Some(wp) = p.weights[i].mul(cn) else {
                        return FmResult::Inconclusive;
                    };
                    let Some(wn) = n.weights[i].mul(cp) else {
                        return FmResult::Inconclusive;
                    };
                    let Some(w) = wp.add(wn) else {
                        return FmResult::Inconclusive;
                    };
                    weights.push(w);
                }

                if coeffs.is_empty() {
                    if const_lhs.is_pos() || (strict && !const_lhs.is_neg()) {
                        return FmResult::Unsat(weights);
                    }
                    continue; // redundant tautology
                }

                // Normalize row by dividing by leading coeff's magnitude to keep fractions small
                if next_rows.len() >= MAX_FM_ROWS {
                    return FmResult::Inconclusive;
                }
                next_rows.push(FmRow {
                    coeffs,
                    const_lhs,
                    strict,
                    weights,
                });
            }
        }
        rows = next_rows;
    }

    // All variables eliminated without contradiction -> SAT! Back-substitute a concrete point.
    let mut assign: BTreeMap<String, Rat> = BTreeMap::new();
    for (var, step_rows) in history.into_iter().rev() {
        let mut lo: Option<(Rat, bool)> = None; // (val, strict_gt)
        let mut hi: Option<(Rat, bool)> = None; // (val, strict_lt)

        for r in &step_rows {
            let Some(&cv) = r.coeffs.get(&var) else {
                continue;
            };
            let mut rem = r.const_lhs;
            let mut ok = true;
            for (k, &ck) in &r.coeffs {
                if k == &var {
                    continue;
                }
                let val = assign.get(k).copied().unwrap_or(Rat::ZERO);
                let Some(prod) = ck.mul(val) else {
                    ok = false;
                    break;
                };
                let Some(sum) = rem.add(prod) else {
                    ok = false;
                    break;
                };
                rem = sum;
            }
            if !ok {
                return FmResult::Inconclusive;
            }
            // cv * var + rem <= 0 (or < 0)
            if cv.is_pos() {
                // var <= -rem / cv
                let Some(neg_rem) = rem.neg() else {
                    return FmResult::Inconclusive;
                };
                let Some(bound) = neg_rem.div(cv) else {
                    return FmResult::Inconclusive;
                };
                hi = match hi {
                    None => Some((bound, r.strict)),
                    Some((cur, cur_s)) => match bound.cmp_rat(cur) {
                        Some(Ordering::Less) => Some((bound, r.strict)),
                        Some(Ordering::Equal) => Some((cur, cur_s || r.strict)),
                        _ => Some((cur, cur_s)),
                    },
                };
            } else if cv.is_neg() {
                // (-cv) * var >= rem => var >= rem / (-cv)
                let Some(pos_c) = cv.neg() else {
                    return FmResult::Inconclusive;
                };
                let Some(bound) = rem.div(pos_c) else {
                    return FmResult::Inconclusive;
                };
                lo = match lo {
                    None => Some((bound, r.strict)),
                    Some((cur, cur_s)) => match bound.cmp_rat(cur) {
                        Some(Ordering::Greater) => Some((bound, r.strict)),
                        Some(Ordering::Equal) => Some((cur, cur_s || r.strict)),
                        _ => Some((cur, cur_s)),
                    },
                };
            }
        }

        let picked = pick_witness_in_interval(lo, hi);
        assign.insert(var, picked);
    }

    FmResult::Sat(assign)
}

fn pick_witness_in_interval(lo: Option<(Rat, bool)>, hi: Option<(Rat, bool)>) -> Rat {
    match (lo, hi) {
        (None, None) => Rat::ZERO,
        (Some((l, s)), None) => {
            let n = if s { l.floor_i128() + 1 } else { l.ceil_i128() };
            Rat::from_int(n.max(0))
        }
        (None, Some((h, s))) => {
            let n = if s { h.ceil_i128() - 1 } else { h.floor_i128() };
            Rat::from_int(n.min(0))
        }
        (Some((l, ls)), Some((h, hs))) => {
            // Try clean integer inside (l, h) first!
            let int_lo = if ls {
                l.floor_i128() + 1
            } else {
                l.ceil_i128()
            };
            let int_hi = if hs {
                h.ceil_i128() - 1
            } else {
                h.floor_i128()
            };
            if int_lo <= int_hi {
                if int_lo <= 0 && 0 <= int_hi {
                    return Rat::ZERO;
                }
                return Rat::from_int(int_lo);
            }
            // No integer in open interval; return midpoint rational
            l.add(h).and_then(|s| s.div(Rat::from_int(2))).unwrap_or(l)
        }
    }
}

/// Checks relational anti-vacuity across all `req` clauses (e.g., `req a > b && b > c && c > a`).
pub fn check_relational_vacuity(contracts: &[ContractClause]) -> Option<(String, Span)> {
    let reqs: Vec<&ContractClause> = contracts
        .iter()
        .filter(|c| c.kind == ContractKind::Req)
        .collect();
    if reqs.is_empty() {
        return None;
    }
    let env = BTreeMap::new();
    let mut dnf: Vec<Vec<LinIneq>> = vec![vec![]];
    for r in &reqs {
        let clauses = lower_formula_dnf(&r.expr, &env, &env, None, false)?;
        dnf = dnf_and(&dnf, &clauses)?;
    }
    if dnf.is_empty() {
        return Some(("precondition simplifies to false".into(), reqs[0].span));
    }
    let all_unsat = dnf
        .iter()
        .all(|conj| matches!(solve_fourier_motzkin(conj), FmResult::Unsat(_)));
    if all_unsat {
        Some((
            "conjunction of `req` preconditions is unsatisfiable (vacuous contract)".into(),
            reqs[0].span,
        ))
    } else {
        None
    }
}

/// Canonical variable name for an expression path (`x`, `self.balance` -> `self__balance`).
fn expr_place_key(expr: &Expr) -> Option<String> {
    match &expr.kind {
        ExprKind::Ident(n) => Some(n.clone()),
        ExprKind::SelfRef => Some("self".into()),
        ExprKind::Field { target, name } => Some(format!("{}__{name}", expr_place_key(target)?)),
        _ => None,
    }
}

fn lower_lin_expr(
    expr: &Expr,
    env: &BTreeMap<String, LinExpr>,
    old_env: &BTreeMap<String, LinExpr>,
    ret_expr: Option<&LinExpr>,
) -> Option<LinExpr> {
    match &expr.kind {
        ExprKind::IntLit(s) => Some(LinExpr::from_const(
            s.replace('_', "").parse::<i128>().ok()?,
        )),
        ExprKind::Grouped(inner) => lower_lin_expr(inner, env, old_env, ret_expr),
        ExprKind::Old(inner) => lower_lin_expr(inner, old_env, old_env, None),
        ExprKind::Ident(name) => {
            if name == "ret"
                && let Some(r) = ret_expr
            {
                return Some(r.clone());
            }
            Some(
                env.get(name)
                    .cloned()
                    .unwrap_or_else(|| LinExpr::from_var(name.clone())),
            )
        }
        ExprKind::Field { .. } => {
            let key = expr_place_key(expr)?;
            Some(
                env.get(&key)
                    .cloned()
                    .unwrap_or_else(|| LinExpr::from_var(key)),
            )
        }
        ExprKind::Unary {
            op: UnaryOp::Neg,
            expr: inner,
        } => lower_lin_expr(inner, env, old_env, ret_expr)?.neg(),
        ExprKind::Binary { op, lhs, rhs } => {
            let l = lower_lin_expr(lhs, env, old_env, ret_expr)?;
            let r = lower_lin_expr(rhs, env, old_env, ret_expr)?;
            match op {
                BinOp::Add => l.add(&r),
                BinOp::Sub => l.sub(&r),
                BinOp::Mul => l.mul(&r),
                _ => None,
            }
        }
        _ => None,
    }
}

fn dnf_and(a: &[Vec<LinIneq>], b: &[Vec<LinIneq>]) -> Option<Vec<Vec<LinIneq>>> {
    let mut out = Vec::new();
    for ca in a {
        for cb in b {
            if out.len() >= MAX_DNF_CLAUSES {
                return None;
            }
            let mut merged = ca.clone();
            merged.extend(cb.iter().cloned());
            out.push(merged);
        }
    }
    Some(out)
}

fn lower_formula_dnf(
    expr: &Expr,
    env: &BTreeMap<String, LinExpr>,
    old_env: &BTreeMap<String, LinExpr>,
    ret_expr: Option<&LinExpr>,
    negated: bool,
) -> Option<Vec<Vec<LinIneq>>> {
    match &expr.kind {
        ExprKind::Grouped(inner) => lower_formula_dnf(inner, env, old_env, ret_expr, negated),
        ExprKind::BoolLit(b) => {
            let effective = if negated { !*b } else { *b };
            Some(if effective { vec![vec![]] } else { vec![] })
        }
        ExprKind::Unary {
            op: UnaryOp::Not,
            expr: inner,
        } => lower_formula_dnf(inner, env, old_env, ret_expr, !negated),
        ExprKind::Binary {
            op: BinOp::And,
            lhs,
            rhs,
        } => {
            if !negated {
                let l = lower_formula_dnf(lhs, env, old_env, ret_expr, false)?;
                let r = lower_formula_dnf(rhs, env, old_env, ret_expr, false)?;
                dnf_and(&l, &r)
            } else {
                // De Morgan: !(A && B) = !A || !B
                let mut l = lower_formula_dnf(lhs, env, old_env, ret_expr, true)?;
                let r = lower_formula_dnf(rhs, env, old_env, ret_expr, true)?;
                if l.len() + r.len() > MAX_DNF_CLAUSES {
                    return None;
                }
                l.extend(r);
                Some(l)
            }
        }
        ExprKind::Binary {
            op: BinOp::Or,
            lhs,
            rhs,
        } => {
            if !negated {
                let mut l = lower_formula_dnf(lhs, env, old_env, ret_expr, false)?;
                let r = lower_formula_dnf(rhs, env, old_env, ret_expr, false)?;
                if l.len() + r.len() > MAX_DNF_CLAUSES {
                    return None;
                }
                l.extend(r);
                Some(l)
            } else {
                // De Morgan: !(A || B) = !A && !B
                let l = lower_formula_dnf(lhs, env, old_env, ret_expr, true)?;
                let r = lower_formula_dnf(rhs, env, old_env, ret_expr, true)?;
                dnf_and(&l, &r)
            }
        }
        ExprKind::Binary { op, lhs, rhs } => {
            let l = lower_lin_expr(lhs, env, old_env, ret_expr)?;
            let r = lower_lin_expr(rhs, env, old_env, ret_expr)?;
            match (op, negated) {
                (BinOp::Le, false) | (BinOp::Gt, true) => Some(vec![vec![LinIneq::le(&l, &r)?]]),
                (BinOp::Lt, false) | (BinOp::Ge, true) => Some(vec![vec![LinIneq::lt(&l, &r)?]]),
                (BinOp::Ge, false) | (BinOp::Lt, true) => Some(vec![vec![LinIneq::le(&r, &l)?]]),
                (BinOp::Gt, false) | (BinOp::Le, true) => Some(vec![vec![LinIneq::lt(&r, &l)?]]),
                (BinOp::Eq, false) | (BinOp::Ne, true) => {
                    Some(vec![vec![LinIneq::le(&l, &r)?, LinIneq::le(&r, &l)?]])
                }
                (BinOp::Ne, false) | (BinOp::Eq, true) => {
                    Some(vec![vec![LinIneq::lt(&l, &r)?], vec![LinIneq::lt(&r, &l)?]])
                }
                _ => None,
            }
        }
        _ => None,
    }
}

#[derive(Debug, Clone)]
struct SymState {
    guards: Vec<LinIneq>,
    env: BTreeMap<String, LinExpr>,
    returned: Option<LinExpr>,
}

fn sym_exec_block(block: &Block, states: Vec<SymState>) -> Option<Vec<SymState>> {
    let mut cur = states;
    for st in &block.stmts {
        let mut next = Vec::new();
        for s in cur {
            if s.returned.is_some() {
                next.push(s);
                continue;
            }
            match &st.kind {
                StmtKind::Let { pattern, value, .. } => {
                    let (Pattern::Ident(name, _) | Pattern::MutIdent(name, _)) = pattern else {
                        return None;
                    };
                    let expr_outcomes = sym_exec_expr(value, s)?;
                    for (mut ns, val) in expr_outcomes {
                        if ns.returned.is_none() {
                            ns.env.insert(name.clone(), val);
                        }
                        next.push(ns);
                    }
                }
                StmtKind::Assign { target, op, value } => {
                    let key = expr_place_key(target)?;
                    let expr_outcomes = sym_exec_expr(value, s)?;
                    for (mut ns, rhs_v) in expr_outcomes {
                        if ns.returned.is_none() {
                            let cur_v = ns
                                .env
                                .get(&key)
                                .cloned()
                                .unwrap_or_else(|| LinExpr::from_var(key.clone()));
                            let updated = match op {
                                AssignOp::Eq => rhs_v,
                                AssignOp::PlusEq => cur_v.add(&rhs_v)?,
                                AssignOp::MinusEq => cur_v.sub(&rhs_v)?,
                                AssignOp::StarEq => cur_v.mul(&rhs_v)?,
                                AssignOp::SlashEq => return None,
                            };
                            ns.env.insert(key.clone(), updated);
                        }
                        next.push(ns);
                    }
                }
                StmtKind::Expr(e) => {
                    let outcomes = sym_exec_expr(e, s)?;
                    for (ns, _) in outcomes {
                        next.push(ns);
                    }
                }
                StmtKind::Pool { .. } => return None,
            }
            if next.len() > MAX_PATHS {
                return None;
            }
        }
        cur = next;
    }

    if let Some(tail) = &block.tail {
        let mut out = Vec::new();
        for s in cur {
            if s.returned.is_some() {
                out.push(s);
                continue;
            }
            for (mut ns, val) in sym_exec_expr(tail, s)? {
                if ns.returned.is_none() {
                    ns.returned = Some(val);
                }
                out.push(ns);
            }
            if out.len() > MAX_PATHS {
                return None;
            }
        }
        Some(out)
    } else {
        Some(cur)
    }
}

fn sym_exec_expr(expr: &Expr, state: SymState) -> Option<Vec<(SymState, LinExpr)>> {
    match &expr.kind {
        ExprKind::Return(Some(inner)) => {
            let mut out = Vec::new();
            for (mut ns, val) in sym_exec_expr(inner, state)? {
                ns.returned = Some(val.clone());
                out.push((ns, val));
            }
            Some(out)
        }
        ExprKind::Block(b) => {
            let res = sym_exec_block(b, vec![state])?;
            let mut out = Vec::new();
            for mut s in res {
                let v = s.returned.take().unwrap_or_else(|| LinExpr::from_const(0));
                out.push((s, v));
            }
            Some(out)
        }
        ExprKind::If {
            cond,
            then_branch,
            else_branch,
        } => {
            let old_empty = BTreeMap::new();
            let then_dnf = lower_formula_dnf(cond, &state.env, &old_empty, None, false)?;
            let else_dnf = lower_formula_dnf(cond, &state.env, &old_empty, None, true)?;
            let mut out = Vec::new();

            for g in then_dnf {
                let mut st = state.clone();
                st.guards.extend(g);
                for mut ns in sym_exec_block(then_branch, vec![st])? {
                    let v = ns
                        .returned
                        .clone()
                        .unwrap_or_else(|| LinExpr::from_const(0));
                    // Only clear `returned` if `then_branch` produced a tail value (not an explicit `return`)
                    if !block_has_explicit_return(then_branch) {
                        ns.returned = None;
                    }
                    out.push((ns, v));
                }
            }

            if let Some(eb) = else_branch {
                for g in else_dnf {
                    let mut st = state.clone();
                    st.guards.extend(g);
                    for (ns, v) in sym_exec_expr(eb, st)? {
                        out.push((ns, v));
                    }
                }
            } else {
                for g in else_dnf {
                    let mut st = state.clone();
                    st.guards.extend(g);
                    out.push((st, LinExpr::from_const(0)));
                }
            }
            if out.len() > MAX_PATHS {
                return None;
            }
            Some(out)
        }
        _ => {
            let old_empty = BTreeMap::new();
            let v = lower_lin_expr(expr, &state.env, &old_empty, None)?;
            Some(vec![(state, v)])
        }
    }
}

fn block_has_explicit_return(b: &Block) -> bool {
    b.stmts.iter().any(|s| match &s.kind {
        StmtKind::Expr(e) => expr_has_explicit_return(e),
        _ => false,
    }) || b.tail.as_ref().is_some_and(|e| expr_has_explicit_return(e))
}

fn expr_has_explicit_return(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Return(_) => true,
        ExprKind::Block(b) => block_has_explicit_return(b),
        ExprKind::If {
            then_branch,
            else_branch,
            ..
        } => {
            block_has_explicit_return(then_branch)
                || else_branch.as_deref().is_some_and(expr_has_explicit_return)
        }
        _ => false,
    }
}

/// Independent concrete evaluator validating candidate integer counterexamples directly
/// against the parsed AST `req`, function body, and `ens` clauses (zero spurious counterexamples!).
fn validate_concrete_counterexample(
    spec_sig: &FnSig,
    impl_decl: &FnDecl,
    ens_expr: &Expr,
    rat_assign: &BTreeMap<String, Rat>,
) -> Option<ValidatedCounterexample> {
    // Build base integer candidate from rational assignment, trying small ±1 neighborhoods if needed.
    let keys: Vec<String> = rat_assign.keys().cloned().collect();
    let base: BTreeMap<String, i128> = rat_assign
        .iter()
        .map(|(k, r)| (k.clone(), r.floor_i128()))
        .collect();

    let mut candidates: Vec<BTreeMap<String, i128>> = vec![base.clone()];
    // Also try ceil rounding for every non-integer coordinate
    let ceil_map: BTreeMap<String, i128> = rat_assign
        .iter()
        .map(|(k, r)| (k.clone(), r.ceil_i128()))
        .collect();
    if ceil_map != base {
        candidates.push(ceil_map);
    }
    for k in &keys {
        for delta in [-1i128, 1i128] {
            let mut c = base.clone();
            if let Some(v) = c.get_mut(k) {
                *v += delta;
            }
            candidates.push(c);
        }
    }

    for cand in candidates {
        if let Some(ce) = eval_concrete_witness(spec_sig, impl_decl, ens_expr, &cand) {
            return Some(ce);
        }
    }
    None
}

fn eval_concrete_witness(
    spec_sig: &FnSig,
    impl_decl: &FnDecl,
    ens_expr: &Expr,
    init_vals: &BTreeMap<String, i128>,
) -> Option<ValidatedCounterexample> {
    // 1. Verify EVERY `req` holds on `init_vals`
    for c in &spec_sig.contracts {
        if c.kind == ContractKind::Req
            && eval_bool_ast(&c.expr, init_vals, init_vals, None) != Some(true)
        {
            return None;
        }
    }

    // 2. Execute function body on a mutable copy of `init_vals`
    let mut post_vals = init_vals.clone();
    let ret = eval_block_ast(&impl_decl.body, &mut post_vals)?;

    // 3. Verify `ens_expr` evaluates strictly to `false`!
    if eval_bool_ast(ens_expr, &post_vals, init_vals, Some(ret)) == Some(false) {
        let mut inputs = BTreeMap::new();
        for (k, v) in init_vals {
            inputs.insert(k.replace("__", "."), v.to_string());
        }
        let mut observed = BTreeMap::new();
        observed.insert("ret".into(), ret.to_string());
        for (k, v) in &post_vals {
            if init_vals.get(k) != Some(v) {
                observed.insert(k.replace("__", "."), v.to_string());
            }
        }
        let mut expected = BTreeMap::new();
        expected.insert("postcondition".into(), "true".into());
        return Some(ValidatedCounterexample {
            validated: true,
            inputs,
            observed,
            expected,
        });
    }
    None
}

fn eval_int_ast(
    expr: &Expr,
    env: &BTreeMap<String, i128>,
    old_env: &BTreeMap<String, i128>,
    ret: Option<i128>,
) -> Option<i128> {
    match &expr.kind {
        ExprKind::IntLit(s) => s.replace('_', "").parse::<i128>().ok(),
        ExprKind::Grouped(inner) => eval_int_ast(inner, env, old_env, ret),
        ExprKind::Old(inner) => eval_int_ast(inner, old_env, old_env, None),
        ExprKind::Ident(n) => {
            if n == "ret" {
                return ret;
            }
            env.get(n).copied()
        }
        ExprKind::Field { .. } => {
            let k = expr_place_key(expr)?;
            env.get(&k).copied()
        }
        ExprKind::Unary {
            op: UnaryOp::Neg,
            expr: inner,
        } => eval_int_ast(inner, env, old_env, ret)?.checked_neg(),
        ExprKind::Binary { op, lhs, rhs } => {
            let l = eval_int_ast(lhs, env, old_env, ret)?;
            let r = eval_int_ast(rhs, env, old_env, ret)?;
            match op {
                BinOp::Add => l.checked_add(r),
                BinOp::Sub => l.checked_sub(r),
                BinOp::Mul => l.checked_mul(r),
                BinOp::Div if r != 0 => l.checked_div(r),
                BinOp::Rem if r != 0 => l.checked_rem(r),
                _ => None,
            }
        }
        _ => None,
    }
}

fn eval_bool_ast(
    expr: &Expr,
    env: &BTreeMap<String, i128>,
    old_env: &BTreeMap<String, i128>,
    ret: Option<i128>,
) -> Option<bool> {
    match &expr.kind {
        ExprKind::BoolLit(b) => Some(*b),
        ExprKind::Grouped(inner) => eval_bool_ast(inner, env, old_env, ret),
        ExprKind::Unary {
            op: UnaryOp::Not,
            expr: inner,
        } => Some(!eval_bool_ast(inner, env, old_env, ret)?),
        ExprKind::Binary {
            op: BinOp::And,
            lhs,
            rhs,
        } => Some(eval_bool_ast(lhs, env, old_env, ret)? && eval_bool_ast(rhs, env, old_env, ret)?),
        ExprKind::Binary {
            op: BinOp::Or,
            lhs,
            rhs,
        } => Some(eval_bool_ast(lhs, env, old_env, ret)? || eval_bool_ast(rhs, env, old_env, ret)?),
        ExprKind::Binary { op, lhs, rhs } => {
            let l = eval_int_ast(lhs, env, old_env, ret)?;
            let r = eval_int_ast(rhs, env, old_env, ret)?;
            Some(match op {
                BinOp::Eq => l == r,
                BinOp::Ne => l != r,
                BinOp::Lt => l < r,
                BinOp::Le => l <= r,
                BinOp::Gt => l > r,
                BinOp::Ge => l >= r,
                _ => return None,
            })
        }
        _ => None,
    }
}

fn eval_block_ast(block: &Block, env: &mut BTreeMap<String, i128>) -> Option<i128> {
    let old = env.clone();
    for st in &block.stmts {
        match &st.kind {
            StmtKind::Let { pattern, value, .. } => {
                let (Pattern::Ident(n, _) | Pattern::MutIdent(n, _)) = pattern else {
                    return None;
                };
                let (v, early) = eval_expr_ast(value, env)?;
                if early {
                    return Some(v);
                }
                env.insert(n.clone(), v);
            }
            StmtKind::Assign { target, op, value } => {
                let key = expr_place_key(target)?;
                let (rhs, early) = eval_expr_ast(value, env)?;
                if early {
                    return Some(rhs);
                }
                let cur = *env.get(&key).unwrap_or(&0);
                let upd = match op {
                    AssignOp::Eq => rhs,
                    AssignOp::PlusEq => cur.checked_add(rhs)?,
                    AssignOp::MinusEq => cur.checked_sub(rhs)?,
                    AssignOp::StarEq => cur.checked_mul(rhs)?,
                    AssignOp::SlashEq if rhs != 0 => cur.checked_div(rhs)?,
                    AssignOp::SlashEq => return None,
                };
                env.insert(key, upd);
            }
            StmtKind::Expr(e) => {
                let (v, early) = eval_expr_ast(e, env)?;
                if early {
                    return Some(v);
                }
            }
            StmtKind::Pool { .. } => return None,
        }
    }
    if let Some(tail) = &block.tail {
        let (v, _) = eval_expr_ast(tail, env)?;
        Some(v)
    } else {
        let _ = old;
        Some(0)
    }
}

fn eval_expr_ast(expr: &Expr, env: &mut BTreeMap<String, i128>) -> Option<(i128, bool)> {
    match &expr.kind {
        ExprKind::Return(Some(inner)) => {
            let (v, _) = eval_expr_ast(inner, env)?;
            Some((v, true))
        }
        ExprKind::Block(b) => Some((eval_block_ast(b, env)?, false)),
        ExprKind::If {
            cond,
            then_branch,
            else_branch,
        } => {
            let c = eval_bool_ast(cond, env, env, None)?;
            if c {
                let v = eval_block_ast(then_branch, env)?;
                Some((v, block_has_explicit_return(then_branch)))
            } else if let Some(eb) = else_branch {
                eval_expr_ast(eb, env)
            } else {
                Some((0, false))
            }
        }
        _ => Some((eval_int_ast(expr, env, env, None)?, false)),
    }
}

/// Emits a hole-free Alethe `la_generic` certificate from an UNSAT Fourier-Motzkin witness
/// and independently verifies it via `trout-kernel::check_alethe_proof`.
fn emit_and_check_farkas_cert(
    atoms: &[LinIneq],
    weights: &[Rat],
    vc_label: &str,
    spec_hash: &str,
    policy: &VerifierPolicy,
) -> ProofStatus {
    let mut lines = Vec::new();
    let mut prem_ids = Vec::new();
    let mut arg_strs = Vec::new();
    for (idx, (atom, &w)) in atoms.iter().zip(weights.iter()).enumerate() {
        if w.is_zero() {
            continue;
        }
        let hid = format!("h{idx}");
        lines.push(format!("(assume {hid} {})", atom.to_alethe()));
        prem_ids.push(hid);
        arg_strs.push(w.to_alethe());
    }
    if prem_ids.is_empty() {
        return ProofStatus::Unknown {
            reason: UnknownReason::CertificateInvalid,
            detail: "empty Farkas witness".into(),
        };
    }
    lines.push(format!(
        "(step t1 (cl) :rule la_generic :premises ({}) :args ({}))",
        prem_ids.join(" "),
        arg_strs.join(" ")
    ));
    let cert_src = lines.join("\n");
    let cache_key = compute_proof_cache_key(&ProofCacheKeyInput {
        regenerated_vc_sexpr: vc_label,
        target_arith_profile: TARGET_ARITH_PROFILE,
        transitive_def_hashes: &[spec_hash.to_string()],
        verifier_policy: &policy.canonical_str(),
    });
    match check_alethe_proof(&cert_src) {
        Ok(checked) => {
            crate::bundle::record_verified_cert(&checked.cert_hash, &cert_src);
            ProofStatus::Proven {
                cert_hash: checked.cert_hash,
                tier: ProofTier::Tier0Builtin,
                cache_key,
            }
        }
        Err(err) => ProofStatus::Unknown {
            reason: err.reason,
            detail: err.message,
        },
    }
}

/// Emits canonical monic positive-leading-coefficient `QF_LRA` SMT-LIB2 scripts for all
/// path/postcondition VCs extracted from an arbitrary linear Trout function AST.
///
/// Every non-trivial linear inequality is normalized so its first variable in sorted
/// declaration order has coefficient `+1` (monic), ensuring `cvc5 1.3.2` produces strictly
/// hole-free Alethe certificates checked by `trout-kernel`!
pub fn extract_monic_smtlib2_vcs(spec_sig: &FnSig, impl_decl: &FnDecl) -> Option<Vec<String>> {
    let ens_clauses: Vec<&ContractClause> = spec_sig
        .contracts
        .iter()
        .filter(|c| c.kind == ContractKind::Ens)
        .collect();
    if ens_clauses.is_empty() {
        return None;
    }

    let empty_env = BTreeMap::new();
    let mut req_dnf: Vec<Vec<LinIneq>> = vec![vec![]];
    for c in &spec_sig.contracts {
        if c.kind == ContractKind::Req {
            let d = lower_formula_dnf(&c.expr, &empty_env, &empty_env, None, false)?;
            req_dnf = dnf_and(&req_dnf, &d)?;
        }
    }

    let paths = sym_exec_block(
        &impl_decl.body,
        vec![SymState {
            guards: Vec::new(),
            env: BTreeMap::new(),
            returned: None,
        }],
    )?;

    let mut scripts = Vec::new();
    for r_conj in &req_dnf {
        for p in &paths {
            let ret_e = p.returned.clone().unwrap_or_else(|| LinExpr::from_const(0));
            for ens in &ens_clauses {
                let neg_ens_dnf =
                    lower_formula_dnf(&ens.expr, &p.env, &empty_env, Some(&ret_e), true)?;
                for n_conj in &neg_ens_dnf {
                    let mut atoms = r_conj.clone();
                    atoms.extend(p.guards.iter().cloned());
                    atoms.extend(n_conj.iter().cloned());
                    if let Some(smt) = format_monic_qflra_vc(&spec_sig.name, &atoms) {
                        scripts.push(smt);
                    }
                }
            }
        }
    }
    Some(scripts)
}

fn format_monic_qflra_vc(symbol: &str, atoms: &[LinIneq]) -> Option<String> {
    // Collect all variables in deterministic sorted order.
    let mut vars: BTreeSet<String> = BTreeSet::new();
    let mut trivial_unsat = false;
    for a in atoms {
        if a.lhs.terms.is_empty() {
            if a.lhs.constant.is_pos() || (a.strict && !a.lhs.constant.is_neg()) {
                trivial_unsat = true;
            }
            continue;
        }
        for v in a.lhs.terms.keys() {
            vars.insert(v.clone());
        }
    }
    if trivial_unsat || vars.is_empty() {
        return None; // Trivially discharged without calling SMT solver
    }

    let mut out = format!("; Trout General AST-to-SMT VC ({symbol})\n(set-logic QF_LRA)\n");
    for v in &vars {
        out.push_str(&format!("(declare-const {v} Real)\n"));
    }

    for a in atoms {
        if a.lhs.terms.is_empty() {
            continue;
        }
        // `lhs <= 0` or `lhs < 0`, where `lhs = sum(c_i * x_i) + k`.
        // Leading variable is the first entry in BTreeMap (matches sorted declaration order!).
        let (_, &lead_c) = a.lhs.terms.iter().next()?;
        // Over integers:
        // - If lead_c < 0: negate both sides -> `(-lhs_vars) >= k` (if !strict) or `(-lhs_vars) >= k + 1` (if strict).
        //   Dividing by |lead_c| gives monic `(>= monic_poly rhs)`.
        // - If lead_c > 0: `lhs_vars <= -k` (if !strict) -> integer `not (lhs_vars >= -k + 1)`;
        //   `lhs_vars < -k` (if strict) -> `not (lhs_vars >= -k)`.
        //   Dividing by lead_c gives monic `(not (>= monic_poly rhs))`.
        if lead_c.is_neg() {
            let scale = lead_c.neg()?; // > 0
            let rhs_raw = if a.strict {
                a.lhs.constant.add(Rat::ONE)?
            } else {
                a.lhs.constant
            };
            let rhs = rhs_raw.div(scale)?;
            let mut terms = Vec::new();
            for (v, &c) in &a.lhs.terms {
                let mc = c.neg()?.div(scale)?;
                if mc == Rat::ONE {
                    terms.push(v.clone());
                } else {
                    terms.push(format!("(* {} {v})", mc.to_smt_real()));
                }
            }
            let lhs_s = if terms.len() == 1 {
                terms[0].clone()
            } else {
                format!("(+ {})", terms.join(" "))
            };
            out.push_str(&format!("(assert (>= {lhs_s} {}))\n", rhs.to_smt_real()));
        } else {
            let scale = lead_c; // > 0
            let rhs_raw = if a.strict {
                a.lhs.constant.neg()?
            } else {
                a.lhs.constant.neg()?.add(Rat::ONE)?
            };
            let rhs = rhs_raw.div(scale)?;
            let mut terms = Vec::new();
            for (v, &c) in &a.lhs.terms {
                let mc = c.div(scale)?;
                if mc == Rat::ONE {
                    terms.push(v.clone());
                } else {
                    terms.push(format!("(* {} {v})", mc.to_smt_real()));
                }
            }
            let lhs_s = if terms.len() == 1 {
                terms[0].clone()
            } else {
                format!("(+ {})", terms.join(" "))
            };
            out.push_str(&format!(
                "(assert (not (>= {lhs_s} {})))\n",
                rhs.to_smt_real()
            ));
        }
    }

    out.push_str("(check-sat)\n(get-proof)\n");
    Some(out)
}

/// General AST-to-SMT symbolic verifier for arbitrary linear-arithmetic Trout functions
/// with `req`, `ens`, `old(...)`, `let`, `mut` assignments, struct fields, and `if/else` paths.
///
/// Returns `Some(obligations)` when the function falls in the supported linear/branching fragment,
/// or `None` when unsupported constructs (e.g. loops, abstract HTTP models, nonlinear ops) are present.
pub fn verify_general_fn(
    qname: &str,
    spec_sig: &FnSig,
    impl_decl: &FnDecl,
    spec_hash: &str,
    policy: &VerifierPolicy,
) -> Option<Vec<ObligationResult>> {
    let ens_clauses: Vec<&ContractClause> = spec_sig
        .contracts
        .iter()
        .filter(|c| c.kind == ContractKind::Ens)
        .collect();
    if ens_clauses.is_empty() {
        return None;
    }

    let empty_env = BTreeMap::new();
    let mut req_dnf: Vec<Vec<LinIneq>> = vec![vec![]];
    for c in &spec_sig.contracts {
        if c.kind == ContractKind::Req {
            let d = lower_formula_dnf(&c.expr, &empty_env, &empty_env, None, false)?;
            req_dnf = dnf_and(&req_dnf, &d)?;
        }
    }

    let paths = sym_exec_block(
        &impl_decl.body,
        vec![SymState {
            guards: Vec::new(),
            env: BTreeMap::new(),
            returned: None,
        }],
    )?;

    let mut obligations = Vec::new();
    let mut proven_count = 0usize;
    let mut last_proven: Option<ProofStatus> = None;

    for ens in &ens_clauses {
        for r_conj in &req_dnf {
            for p in &paths {
                let ret_e = p.returned.clone().unwrap_or_else(|| LinExpr::from_const(0));
                let neg_ens_dnf =
                    lower_formula_dnf(&ens.expr, &p.env, &empty_env, Some(&ret_e), true)?;
                for n_conj in &neg_ens_dnf {
                    let mut atoms = r_conj.clone();
                    atoms.extend(p.guards.iter().cloned());
                    atoms.extend(n_conj.iter().cloned());

                    match solve_fourier_motzkin(&atoms) {
                        FmResult::Unsat(weights) => {
                            let vc_label = format!("(vc general_post {qname} #{proven_count})");
                            let status = emit_and_check_farkas_cert(
                                &atoms, &weights, &vc_label, spec_hash, policy,
                            );
                            if !status.is_proven() {
                                obligations.push(ObligationResult {
                                    code: "V0402",
                                    kind: "certificate_check_failed",
                                    message: format!(
                                        "General VC certificate failed kernel verification for `{qname}`."
                                    ),
                                    span: impl_decl.sig.span,
                                    contract_span: Some(ens.span),
                                    status,
                                });
                                return Some(obligations);
                            }
                            proven_count += 1;
                            last_proven = Some(status);
                        }
                        FmResult::Sat(rat_assign) => {
                            // Try to independently validate a concrete integer counterexample!
                            if let Some(ce) = validate_concrete_counterexample(
                                spec_sig,
                                impl_decl,
                                &ens.expr,
                                &rat_assign,
                            ) {
                                obligations.push(ObligationResult {
                                    code: "V0104",
                                    kind: "postcondition_failed",
                                    message: format!(
                                        "Postcondition for `{qname}` refuted on validated concrete inputs {:?} (observed {:?}).",
                                        ce.inputs, ce.observed
                                    ),
                                    span: impl_decl.sig.span,
                                    contract_span: Some(ens.span),
                                    status: ProofStatus::Refuted { counterexample: ce },
                                });
                                return Some(obligations);
                            }
                            // Rational SAT point had no integer counterexample (e.g. strict `Int` gap):
                            // escalate to live Tier 1 cvc5 on monic VC if installed, else honest Unknown!
                            if cvc5_available()
                                && let Some(smt) = format_monic_qflra_vc(qname, &atoms)
                            {
                                let t1 = solve_with_cvc5_alethe(&smt, spec_hash, policy);
                                if t1.is_proven() {
                                    proven_count += 1;
                                    last_proven = Some(t1);
                                    continue;
                                }
                            }
                            obligations.push(ObligationResult {
                                code: "V0402",
                                kind: "integer_gap_inconclusive",
                                message: format!(
                                    "Verification inconclusive for `{qname}`: linear relaxation had a fractional witness without an integer counterexample."
                                ),
                                span: impl_decl.sig.span,
                                contract_span: Some(ens.span),
                                status: ProofStatus::Unknown {
                                    reason: UnknownReason::CounterexampleSpurious,
                                    detail: "fractional linear relaxation witness did not validate as an integer counterexample".into(),
                                },
                            });
                            return Some(obligations);
                        }
                        FmResult::Inconclusive => {
                            return None;
                        }
                    }
                }
            }
        }
    }

    if let Some(st) = last_proven {
        obligations.push(ObligationResult {
            code: "V0104",
            kind: "postcondition_proven",
            message: format!(
                "All {} postcondition clause(s) ({proven_count} path VC(s)) for `{qname}` proved via exact Farkas certificates checked by trout-kernel.",
                ens_clauses.len()
            ),
            span: impl_decl.sig.span,
            contract_span: Some(ens_clauses[0].span),
            status: st,
        });
        return Some(obligations);
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify_workspace;
    use trout_syntax::parse_source;

    #[test]
    fn general_vc_proves_arbitrary_user_functions_with_branches_and_old() {
        let src = r#"
pub fn bounded_add(a: i64, b: i64) -> i64
  req a >= 0 && a <= 1000
  req b >= 0 && b <= 1000
  ens ret == a + b
  ens ret >= 0 && ret <= 2000
{
    a + b
}

pub fn clamp(x: i64, lo: i64, hi: i64) -> i64
  req lo <= hi
  ens ret >= lo && ret <= hi
{
    if x < lo {
        lo
    } else if x > hi {
        hi
    } else {
        x
    }
}

pub fn abs_i64(x: i64) -> i64
  req x >= -1000000
  ens ret >= 0
{
    if x < 0 {
        -x
    } else {
        x
    }
}

pub fn reserve_units(avail: i64, qty: i64) -> i64
  req avail >= 0 && qty >= 1 && qty <= avail
  ens ret == avail - qty
  ens ret >= 0 && ret < avail
{
    let rem = avail - qty
    rem
}

pub fn deposit(mut bal: i64, amt: i64) -> i64
  req bal >= 0 && amt >= 1
  ens ret == old(bal) + amt
  ens ret > old(bal)
{
    bal += amt
    bal
}

struct Account {
    balance: i64,
    tx_count: i64,
}

impl Account {
    pub fn credit(mut self, amount: i64) -> i64
      req self.balance >= 0 && amount >= 1
      ens self.balance == old(self.balance) + amount
      ens self.tx_count == old(self.tx_count) + 1
      ens ret == self.balance && ret > old(self.balance)
    {
        self.balance += amount
        self.tx_count += 1
        self.balance
    }
}
"#;
        let file = parse_source(src).expect("parse general verified Trout file");
        let reports = verify_workspace(&[file], &[], &VerifierPolicy::default());
        assert_eq!(reports.len(), 6);
        for rep in &reports {
            assert!(
                rep.overall.is_proven(),
                "expected `{}` to be PROVEN, got: {:?}",
                rep.symbol,
                rep
            );
        }
    }

    #[test]
    fn general_vc_refutes_broken_mutants_with_validated_concrete_counterexamples() {
        let broken_clamp = r#"
pub fn broken_clamp(x: i64, lo: i64, hi: i64) -> i64
  req lo <= hi
  ens ret >= lo && ret <= hi
{
    if x < lo {
        lo
    } else {
        x
    }
}
"#;
        let f1 = parse_source(broken_clamp).unwrap();
        let r1 = verify_workspace(&[f1], &[], &VerifierPolicy::default());
        assert_eq!(r1.len(), 1);
        match &r1[0].overall {
            ProofStatus::Refuted { counterexample } => {
                assert!(counterexample.validated);
                let x: i128 = counterexample.inputs["x"].parse().unwrap();
                let lo: i128 = counterexample.inputs["lo"].parse().unwrap();
                let hi: i128 = counterexample.inputs["hi"].parse().unwrap();
                assert!(lo <= hi, "counterexample must satisfy req");
                assert!(x > hi, "counterexample must violate ret <= hi");
            }
            other => panic!("expected Refuted for broken_clamp, got {other:?}"),
        }

        let broken_reserve = r#"
pub fn broken_reserve(avail: i64, qty: i64) -> i64
  req avail >= 0 && qty >= 1 && qty <= avail
  ens ret >= 0 && ret < avail
{
    avail
}
"#;
        let f2 = parse_source(broken_reserve).unwrap();
        let r2 = verify_workspace(&[f2], &[], &VerifierPolicy::default());
        assert!(matches!(
            &r2[0].overall,
            ProofStatus::Refuted { counterexample } if counterexample.validated
        ));

        // Relational anti-vacuity (`a > b && b > c && c > a`) -> V0201!
        let rel_vacuous = r#"
pub fn impossible_order(a: i64, b: i64, c: i64) -> i64
  req a > b && b > c && c > a
  ens ret == 0
{
    0
}
"#;
        let f3 = parse_source(rel_vacuous).unwrap();
        let r3 = verify_workspace(&[f3], &[], &VerifierPolicy::default());
        assert_eq!(r3[0].obligations[0].code, "V0201");
        assert!(matches!(r3[0].overall, ProofStatus::Refuted { .. }));
    }

    #[test]
    fn general_ast_to_smt_live_cvc5_alethe_verification_when_installed() {
        if !cvc5_available() {
            return;
        }
        let src = r#"
pub fn clamp(x: i64, lo: i64, hi: i64) -> i64
  req lo <= hi
  ens ret >= lo && ret <= hi
{
    if x < lo {
        lo
    } else if x > hi {
        hi
    } else {
        x
    }
}

pub fn reserve_units(avail: i64, qty: i64) -> i64
  req avail >= 0 && qty >= 1 && qty <= avail
  ens ret >= 0 && ret < avail
{
    let rem = avail - qty
    rem
}

pub fn deposit(mut bal: i64, amt: i64) -> i64
  req bal >= 0 && amt >= 1
  ens ret == old(bal) + amt
  ens ret > old(bal)
{
    bal += amt
    bal
}

pub fn transitive_bound(a: i64, b: i64, c: i64) -> i64
  req a >= b && b >= c
  ens ret >= c
{
    a
}
"#;
        let file = parse_source(src).unwrap();
        let mut total_vcs = 0usize;
        for item in &file.items {
            if let TopItemKind::Fn(decl) = &item.kind {
                let vcs = extract_monic_smtlib2_vcs(&decl.sig, decl)
                    .expect("AST-to-SMT extraction failed");
                for (i, vc) in vcs.iter().enumerate() {
                    let st = solve_with_cvc5_alethe(
                        vc,
                        "sha256:general-ast-ci",
                        &VerifierPolicy::default(),
                    );
                    eprintln!("live cvc5 AST VC [{} #{i}] -> {st:?}", decl.sig.name);
                    assert!(
                        matches!(
                            st,
                            ProofStatus::Proven {
                                tier: ProofTier::Tier1AletheKernel,
                                ..
                            }
                        ),
                        "AST-extracted VC `{} #{i}` must verify hole-free via cvc5 -> trout-kernel:\n{vc}\nstatus={st:?}",
                        decl.sig.name
                    );
                    total_vcs += 1;
                }
            }
        }
        assert!(total_vcs >= 6, "expected >= 6 live AST-extracted SMT VCs");
    }
}
