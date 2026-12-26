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

use crate::tier1::{ProofEvidence, prove_tier1, tier1_available};
use crate::{Callee, Callees, ObligationResult};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use trout_check::{TARGET_ARITH_PROFILE, VerifierPolicy};
use trout_kernel::alethe::I256;
use trout_kernel::{
    ProofCacheKeyInput, ProofStatus, ProofTier, Signature, UnknownReason, ValidatedCounterexample,
    check_alethe_proof, compute_proof_cache_key,
};
use trout_syntax::ast::*;
use trout_syntax::span::Span;

const MAX_PATHS: usize = 64;
const MAX_DNF_CLAUSES: usize = 64;
const MAX_FM_VARS: usize = 12;
const MAX_FM_ROWS: usize = 256;

/// Exact reduced rational (`den > 0`) using overflow-checked `I256` arithmetic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rat {
    num: I256,
    den: I256,
}

impl Rat {
    const ZERO: Self = Self {
        num: I256::ZERO,
        den: I256::ONE,
    };
    const ONE: Self = Self {
        num: I256::ONE,
        den: I256::ONE,
    };

    const fn from_int(n: i128) -> Self {
        Self {
            num: I256::from_i128(n),
            den: I256::ONE,
        }
    }

    const fn from_i256(n: I256) -> Self {
        Self {
            num: n,
            den: I256::ONE,
        }
    }

    fn new(mut num: I256, mut den: I256) -> Option<Self> {
        if den.is_zero() {
            return None;
        }
        if den.is_neg() {
            num = num.neg();
            den = den.neg();
        }
        if num.is_zero() {
            return Some(Self::ZERO);
        }
        let g = num.gcd(den);
        Some(Self {
            num: num.checked_div(g)?,
            den: den.checked_div(g)?,
        })
    }

    fn neg(self) -> Option<Self> {
        Some(Self {
            num: self.num.neg(),
            den: self.den,
        })
    }

    fn add(self, rhs: Self) -> Option<Self> {
        let g = self.den.gcd(rhs.den);
        let rhs_den_g = rhs.den.checked_div(g)?;
        let self_den_g = self.den.checked_div(g)?;
        let a = self.num.checked_mul(rhs_den_g)?;
        let b = rhs.num.checked_mul(self_den_g)?;
        let num = a.checked_add(b)?;
        let den = self.den.checked_mul(rhs_den_g)?;
        Self::new(num, den)
    }

    fn sub(self, rhs: Self) -> Option<Self> {
        self.add(rhs.neg()?)
    }

    fn mul(self, rhs: Self) -> Option<Self> {
        if self.num.is_zero() || rhs.num.is_zero() {
            return Some(Self::ZERO);
        }
        let g1 = self.num.gcd(rhs.den);
        let g2 = rhs.num.gcd(self.den);
        let num = self
            .num
            .checked_div(g1)?
            .checked_mul(rhs.num.checked_div(g2)?)?;
        let den = self
            .den
            .checked_div(g2)?
            .checked_mul(rhs.den.checked_div(g1)?)?;
        Self::new(num, den)
    }

    fn div(self, rhs: Self) -> Option<Self> {
        if rhs.num.is_zero() {
            return None;
        }
        let inv = Self::new(rhs.den, rhs.num)?;
        self.mul(inv)
    }

    fn is_zero(self) -> bool {
        self.num.is_zero()
    }
    fn is_pos(self) -> bool {
        self.num.is_pos()
    }
    fn is_neg(self) -> bool {
        self.num.is_neg()
    }

    fn cmp_rat(self, other: Self) -> Option<Ordering> {
        let diff = self.sub(other)?;
        Some(diff.num.cmp(&I256::ZERO))
    }

    fn floor_i256(self) -> I256 {
        let Some((q, r)) = self.num.div_rem(self.den) else {
            return I256::ZERO;
        };
        if self.num.is_neg() && !r.is_zero() {
            q.checked_sub(I256::ONE).unwrap_or(q)
        } else {
            q
        }
    }

    fn ceil_i256(self) -> I256 {
        let Some((q, r)) = self.num.div_rem(self.den) else {
            return I256::ZERO;
        };
        if !self.num.is_neg() && !r.is_zero() {
            q.checked_add(I256::ONE).unwrap_or(q)
        } else {
            q
        }
    }

    fn to_alethe(self) -> String {
        if self.den == 1 {
            if self.num.is_neg() {
                format!("(- {})", self.num.abs_string())
            } else {
                self.num.to_string()
            }
        } else if self.num.is_neg() {
            format!("(- (/ {} {}))", self.num.abs_string(), self.den)
        } else {
            format!("(/ {} {})", self.num, self.den)
        }
    }

    fn to_smt_real(self) -> String {
        if self.den == 1 {
            if self.num.is_neg() {
                format!("(- {})", self.num.abs_string())
            } else {
                self.num.to_string()
            }
        } else if self.num.is_neg() {
            format!("(/ (- {}) {})", self.num.abs_string(), self.den)
        } else {
            format!("(/ {} {})", self.num, self.den)
        }
    }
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

    fn from_i256(n: I256) -> Self {
        Self {
            terms: BTreeMap::new(),
            constant: Rat::from_i256(n),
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

    fn is_integral(&self) -> bool {
        self.constant.den == 1 && self.terms.values().all(|r| r.den == 1)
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

    /// Integer-tight strict inequality: `a < b` <=> `a + 1 <= b` when both sides are integral.
    fn int_lt(a: &LinExpr, b: &LinExpr) -> Option<Self> {
        if a.is_integral()
            && b.is_integral()
            && let Some(a_plus_1) = a.add(&LinExpr::from_const(1))
        {
            return Self::le(&a_plus_1, b);
        }
        Self::lt(a, b)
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
            let n = if s {
                l.floor_i256()
                    .checked_add(I256::ONE)
                    .unwrap_or_else(|| l.floor_i256())
            } else {
                l.ceil_i256()
            };
            Rat::from_i256(n.max(I256::ZERO))
        }
        (None, Some((h, s))) => {
            let n = if s {
                h.ceil_i256()
                    .checked_sub(I256::ONE)
                    .unwrap_or_else(|| h.ceil_i256())
            } else {
                h.floor_i256()
            };
            Rat::from_i256(n.min(I256::ZERO))
        }
        (Some((l, ls)), Some((h, hs))) => {
            // Try clean integer inside (l, h) first!
            let int_lo = if ls {
                l.floor_i256()
                    .checked_add(I256::ONE)
                    .unwrap_or_else(|| l.floor_i256())
            } else {
                l.ceil_i256()
            };
            let int_hi = if hs {
                h.ceil_i256()
                    .checked_sub(I256::ONE)
                    .unwrap_or_else(|| h.ceil_i256())
            } else {
                h.floor_i256()
            };
            if int_lo <= int_hi {
                if int_lo <= I256::ZERO && I256::ZERO <= int_hi {
                    return Rat::ZERO;
                }
                return Rat::from_i256(int_lo);
            }
            // No integer in open interval; return midpoint rational
            l.add(h).and_then(|s| s.div(Rat::from_int(2))).unwrap_or(l)
        }
    }
}

/// Checks relational anti-vacuity across all `req` clauses (e.g., `req a > b && b > c && c > a`).
pub fn check_relational_vacuity(contracts: &[ContractClause]) -> Option<(String, Span)> {
    check_relational_vacuity_with_env(contracts, &BTreeMap::new(), &[])
}

/// Checks relational anti-vacuity across all `req` clauses using parameter types from `sig`.
pub(crate) fn check_relational_vacuity_for_sig(sig: &FnSig) -> Option<(String, Span)> {
    let sig_env = seed_sig_env(sig)?;
    check_relational_vacuity_with_env(&sig.contracts, &sig_env.init_env, &sig_env.type_guards)
}

fn check_relational_vacuity_with_env(
    contracts: &[ContractClause],
    init_env: &BTreeMap<String, SymVal>,
    type_guards: &[LinIneq],
) -> Option<(String, Span)> {
    let reqs: Vec<&ContractClause> = contracts
        .iter()
        .filter(|c| c.kind == ContractKind::Req)
        .collect();
    if reqs.is_empty() {
        return None;
    }
    let no_callees = Callees::default();
    let mut dnf: Vec<Vec<LinIneq>> = vec![type_guards.to_vec()];
    for r in &reqs {
        let bf = lower_bool_form(&r.expr, init_env, init_env, None, &no_callees, 0)?;
        dnf = dnf_and(&dnf, &bf.pos)?;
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

/// Dots cannot occur in a source identifier. In particular, `x.n` and `x__n` must stay distinct.
fn expr_place_key(expr: &Expr) -> Option<String> {
    match &expr.kind {
        ExprKind::Ident(n) => Some(n.clone()),
        ExprKind::SelfRef => Some("self".into()),
        ExprKind::Field { target, name } => Some(format!("{}.{name}", expr_place_key(target)?)),
        _ => None,
    }
}

fn type_last_ident(ty: &TypeExpr) -> Option<&str> {
    match &ty.kind {
        TypeKind::Named { path, .. } => Some(path.last_ident()),
        _ => None,
    }
}

fn is_bool_type(ty: &TypeExpr) -> bool {
    type_last_ident(ty) == Some("bool")
}

fn is_float_type(ty: &TypeExpr) -> bool {
    matches!(type_last_ident(ty), Some("f32" | "f64" | "real"))
}

fn is_unsigned_int_type(ty: &TypeExpr) -> bool {
    matches!(
        type_last_ident(ty),
        Some("u8" | "u16" | "u32" | "u64" | "u128" | "usize")
    )
}

/// Boolean predicate over linear arithmetic stored as both positive (`pos`) and negated (`neg`) DNF.
/// Maintaining both polarities allows exact equivalence splitting (`P == Q` via `P => Q` & `Q => P`)
/// and `if/else` boolean formulas without exponential negation blowup.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BoolForm {
    pos: Vec<Vec<LinIneq>>,
    neg: Vec<Vec<LinIneq>>,
}

impl BoolForm {
    fn from_const(b: bool) -> Self {
        if b {
            Self {
                pos: vec![vec![]],
                neg: vec![],
            }
        } else {
            Self {
                pos: vec![],
                neg: vec![vec![]],
            }
        }
    }

    /// Encodes a boolean variable `v` as `v >= 1` (true) vs `v <= 0` (false).
    /// Their conjunction `1 <= v /\ v <= 0` sums to `1 <= 0` (Farkas weights 1, 1).
    fn from_var(name: impl Into<String>) -> Self {
        let v = LinExpr::from_var(name);
        Self {
            pos: vec![vec![
                LinIneq::le(&LinExpr::from_const(1), &v).expect("1 - v fits i128"),
            ]],
            neg: vec![vec![
                LinIneq::le(&v, &LinExpr::from_const(0)).expect("v - 0 fits i128"),
            ]],
        }
    }

    fn not(&self) -> Self {
        Self {
            pos: self.neg.clone(),
            neg: self.pos.clone(),
        }
    }

    fn and(&self, other: &Self) -> Option<Self> {
        Some(Self {
            pos: dnf_and(&self.pos, &other.pos)?,
            neg: dnf_or(&self.neg, &other.neg)?,
        })
    }

    fn or(&self, other: &Self) -> Option<Self> {
        Some(Self {
            pos: dnf_or(&self.pos, &other.pos)?,
            neg: dnf_and(&self.neg, &other.neg)?,
        })
    }

    /// Equivalence `P == Q`: positive `(P && Q) || (!P && !Q)`, negated `(P && !Q) || (!P && Q)`.
    fn iff(&self, other: &Self) -> Option<Self> {
        let pp = dnf_and(&self.pos, &other.pos)?;
        let nn = dnf_and(&self.neg, &other.neg)?;
        let pn = dnf_and(&self.pos, &other.neg)?;
        let np = dnf_and(&self.neg, &other.pos)?;
        Some(Self {
            pos: dnf_or(&pp, &nn)?,
            neg: dnf_or(&pn, &np)?,
        })
    }

    fn xor(&self, other: &Self) -> Option<Self> {
        Some(self.iff(other)?.not())
    }

    fn ite(cond: &Self, then_f: &Self, else_f: &Self) -> Option<Self> {
        let t_pos = dnf_and(&cond.pos, &then_f.pos)?;
        let e_pos = dnf_and(&cond.neg, &else_f.pos)?;
        let t_neg = dnf_and(&cond.pos, &then_f.neg)?;
        let e_neg = dnf_and(&cond.neg, &else_f.neg)?;
        Some(Self {
            pos: dnf_or(&t_pos, &e_pos)?,
            neg: dnf_or(&t_neg, &e_neg)?,
        })
    }

    fn from_int_cmp(op: BinOp, l: &LinExpr, r: &LinExpr) -> Option<Self> {
        match op {
            BinOp::Le => Some(Self {
                pos: vec![vec![LinIneq::le(l, r)?]],
                neg: vec![vec![LinIneq::int_lt(r, l)?]],
            }),
            BinOp::Lt => Some(Self {
                pos: vec![vec![LinIneq::int_lt(l, r)?]],
                neg: vec![vec![LinIneq::le(r, l)?]],
            }),
            BinOp::Ge => Some(Self {
                pos: vec![vec![LinIneq::le(r, l)?]],
                neg: vec![vec![LinIneq::int_lt(l, r)?]],
            }),
            BinOp::Gt => Some(Self {
                pos: vec![vec![LinIneq::int_lt(r, l)?]],
                neg: vec![vec![LinIneq::le(l, r)?]],
            }),
            BinOp::Eq => Some(Self {
                pos: vec![vec![LinIneq::le(l, r)?, LinIneq::le(r, l)?]],
                neg: vec![vec![LinIneq::int_lt(l, r)?], vec![LinIneq::int_lt(r, l)?]],
            }),
            BinOp::Ne => Some(Self {
                pos: vec![vec![LinIneq::int_lt(l, r)?], vec![LinIneq::int_lt(r, l)?]],
                neg: vec![vec![LinIneq::le(l, r)?, LinIneq::le(r, l)?]],
            }),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
enum SymVal {
    Int(LinExpr),
    Bool(BoolForm),
}

#[derive(Debug, Clone)]
struct SigEnv {
    init_env: BTreeMap<String, SymVal>,
    type_guards: Vec<LinIneq>,
    bool_params: BTreeSet<String>,
    unsigned_params: BTreeSet<String>,
    param_names: Vec<String>,
}

fn seed_sig_env(sig: &FnSig) -> Option<SigEnv> {
    if sig.ret_type.as_ref().is_some_and(is_float_type) {
        return None;
    }
    let mut init_env = BTreeMap::new();
    let mut type_guards = Vec::new();
    let mut bool_params = BTreeSet::new();
    let mut unsigned_params = BTreeSet::new();
    let mut param_names = Vec::new();

    for p in &sig.params {
        if let Param::Named {
            name,
            ty: ParamType::Type(ty),
            ..
        } = p
        {
            if is_float_type(ty) {
                return None;
            }
            param_names.push(name.clone());
            if is_bool_type(ty) {
                init_env.insert(name.clone(), SymVal::Bool(BoolForm::from_var(name.clone())));
                bool_params.insert(name.clone());
            } else {
                let v = LinExpr::from_var(name.clone());
                if is_unsigned_int_type(ty) {
                    type_guards.push(LinIneq::le(&LinExpr::from_const(0), &v)?);
                    unsigned_params.insert(name.clone());
                }
                init_env.insert(name.clone(), SymVal::Int(v));
            }
        }
    }

    Some(SigEnv {
        init_env,
        type_guards,
        bool_params,
        unsigned_params,
        param_names,
    })
}

fn lower_lin_expr_val(
    expr: &Expr,
    env: &BTreeMap<String, SymVal>,
    old_env: &BTreeMap<String, SymVal>,
    ret_val: Option<&SymVal>,
) -> Option<LinExpr> {
    match &expr.kind {
        ExprKind::IntLit(s) => Some(LinExpr::from_i256(I256::parse_trout_int(s)?)),
        ExprKind::Path(p) => Some(LinExpr::from_i256(structured::int_const_path(p)?)),
        ExprKind::Grouped(inner) => lower_lin_expr_val(inner, env, old_env, ret_val),
        ExprKind::Block(b) if b.stmts.is_empty() => {
            lower_lin_expr_val(b.tail.as_deref()?, env, old_env, ret_val)
        }
        ExprKind::Old(inner) => lower_lin_expr_val(inner, old_env, old_env, None),
        ExprKind::Ident(name) => {
            if name == "ret"
                && let Some(rv) = ret_val
            {
                return match rv {
                    SymVal::Int(e) => Some(e.clone()),
                    SymVal::Bool(_) => None,
                };
            }
            match env.get(name) {
                Some(SymVal::Int(e)) => Some(e.clone()),
                Some(SymVal::Bool(_)) => None,
                None => Some(LinExpr::from_var(name.clone())),
            }
        }
        ExprKind::Field { .. } => {
            let key = expr_place_key(expr)?;
            match env.get(&key) {
                Some(SymVal::Int(e)) => Some(e.clone()),
                Some(SymVal::Bool(_)) => None,
                None => Some(LinExpr::from_var(key)),
            }
        }
        ExprKind::Unary {
            op: UnaryOp::Neg,
            expr: inner,
        } => lower_lin_expr_val(inner, env, old_env, ret_val)?.neg(),
        ExprKind::Binary { op, lhs, rhs } => {
            let l = lower_lin_expr_val(lhs, env, old_env, ret_val)?;
            let r = lower_lin_expr_val(rhs, env, old_env, ret_val)?;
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

fn dnf_or(a: &[Vec<LinIneq>], b: &[Vec<LinIneq>]) -> Option<Vec<Vec<LinIneq>>> {
    if a.len() + b.len() > MAX_DNF_CLAUSES {
        return None;
    }
    let mut out = Vec::with_capacity(a.len() + b.len());
    out.extend(a.iter().cloned());
    out.extend(b.iter().cloned());
    Some(out)
}

fn is_ident_ret(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Ident(n) => n == "ret",
        ExprKind::Grouped(inner) => is_ident_ret(inner),
        _ => false,
    }
}

fn expr_mentions_ret(expr: &Expr) -> bool {
    let mut found = false;
    trout_syntax::visit::expr(expr, &mut |e| {
        if matches!(&e.kind, ExprKind::Ident(n) if n == "ret") {
            found = true;
        }
    });
    found
}

/// Extracts `rhs` from a single postcondition of the form `ens ret == <rhs>` or `ens <rhs> == ret`.
fn extract_ret_equiv_expr<'a>(ens_clauses: &[&'a ContractClause]) -> Option<&'a Expr> {
    if ens_clauses.len() != 1 {
        return None;
    }
    let mut expr = &ens_clauses[0].expr;
    while let ExprKind::Grouped(inner) = &expr.kind {
        expr = inner;
    }
    let ExprKind::Binary {
        op: BinOp::Eq,
        lhs,
        rhs,
    } = &expr.kind
    else {
        return None;
    };
    if is_ident_ret(lhs) && !expr_mentions_ret(rhs) {
        Some(rhs)
    } else if is_ident_ret(rhs) && !expr_mentions_ret(lhs) {
        Some(lhs)
    } else {
        None
    }
}

fn lower_bool_form(
    expr: &Expr,
    env: &BTreeMap<String, SymVal>,
    old_env: &BTreeMap<String, SymVal>,
    ret_val: Option<&SymVal>,
    callees: &Callees<'_>,
    depth: usize,
) -> Option<BoolForm> {
    match &expr.kind {
        ExprKind::Grouped(inner) => lower_bool_form(inner, env, old_env, ret_val, callees, depth),
        ExprKind::Block(b) if b.stmts.is_empty() => {
            lower_bool_form(b.tail.as_deref()?, env, old_env, ret_val, callees, depth)
        }
        ExprKind::BoolLit(b) => Some(BoolForm::from_const(*b)),
        ExprKind::Old(inner) => lower_bool_form(inner, old_env, old_env, None, callees, depth),
        ExprKind::Ident(name) => {
            if name == "ret"
                && let Some(SymVal::Bool(bf)) = ret_val
            {
                return Some(bf.clone());
            }
            if let Some(SymVal::Bool(bf)) = env.get(name) {
                return Some(bf.clone());
            }
            None
        }
        ExprKind::Field { .. } => {
            let key = expr_place_key(expr)?;
            if let Some(SymVal::Bool(bf)) = env.get(&key) {
                return Some(bf.clone());
            }
            None
        }
        ExprKind::Unary {
            op: UnaryOp::Not,
            expr: inner,
        } => Some(lower_bool_form(inner, env, old_env, ret_val, callees, depth)?.not()),
        ExprKind::Binary {
            op: BinOp::And,
            lhs,
            rhs,
        } => {
            let l = lower_bool_form(lhs, env, old_env, ret_val, callees, depth)?;
            let r = lower_bool_form(rhs, env, old_env, ret_val, callees, depth)?;
            l.and(&r)
        }
        ExprKind::Binary {
            op: BinOp::Or,
            lhs,
            rhs,
        } => {
            let l = lower_bool_form(lhs, env, old_env, ret_val, callees, depth)?;
            let r = lower_bool_form(rhs, env, old_env, ret_val, callees, depth)?;
            l.or(&r)
        }
        ExprKind::Binary {
            op: op @ (BinOp::Eq | BinOp::Ne),
            lhs,
            rhs,
        } => {
            if let (Some(l), Some(r)) = (
                lower_lin_expr_val(lhs, env, old_env, ret_val),
                lower_lin_expr_val(rhs, env, old_env, ret_val),
            ) {
                return BoolForm::from_int_cmp(*op, &l, &r);
            }
            let l = lower_bool_form(lhs, env, old_env, ret_val, callees, depth)?;
            let r = lower_bool_form(rhs, env, old_env, ret_val, callees, depth)?;
            if *op == BinOp::Eq {
                l.iff(&r)
            } else {
                l.xor(&r)
            }
        }
        ExprKind::Binary { op, lhs, rhs } => {
            let l = lower_lin_expr_val(lhs, env, old_env, ret_val)?;
            let r = lower_lin_expr_val(rhs, env, old_env, ret_val)?;
            BoolForm::from_int_cmp(*op, &l, &r)
        }
        ExprKind::If {
            cond,
            then_branch,
            else_branch,
        } => {
            if !then_branch.stmts.is_empty() {
                return None;
            }
            let te = then_branch.tail.as_deref()?;
            let eb = else_branch.as_deref()?;
            let c = lower_bool_form(cond, env, old_env, ret_val, callees, depth)?;
            let t = lower_bool_form(te, env, old_env, ret_val, callees, depth)?;
            let e = lower_bool_form(eb, env, old_env, ret_val, callees, depth)?;
            BoolForm::ite(&c, &t, &e)
        }
        ExprKind::Call { callee, args } if depth < 4 => {
            let name = direct_call_name(callee)?;
            let f = *callees.get(&name)?;
            if !f.sig.generics.is_empty()
                || !f.sig.effects.is_empty()
                || !f.sig.ret_type.as_ref().is_some_and(is_bool_type)
                || f.requirements().next().is_some()
            {
                return None;
            }
            let ens: Vec<&ContractClause> = f
                .sig
                .contracts
                .iter()
                .filter(|c| c.kind == ContractKind::Ens)
                .collect();
            let rhs = extract_ret_equiv_expr(&ens)?;
            if f.sig.params.len() != args.len() {
                return None;
            }
            let mut callee_env = BTreeMap::new();
            for (p, a) in f.sig.params.iter().zip(args.iter()) {
                let Param::Named {
                    name: pname,
                    mode: ParamMode::In,
                    ty: ParamType::Type(ty),
                    ..
                } = p
                else {
                    return None;
                };
                if a.mode != ParamMode::In || is_float_type(ty) {
                    return None;
                }
                let aval = if is_bool_type(ty) {
                    SymVal::Bool(lower_bool_form(
                        &a.expr, env, old_env, ret_val, callees, depth,
                    )?)
                } else {
                    SymVal::Int(lower_lin_expr_val(&a.expr, env, old_env, ret_val)?)
                };
                callee_env.insert(pname.clone(), aval);
            }
            lower_bool_form(rhs, &callee_env, &callee_env, None, callees, depth + 1)
        }
        _ => None,
    }
}

/// Keep the entire path so that `Budget::spend` cannot pick up `spend`'s contract.
pub(crate) fn direct_call_name(callee: &Expr) -> Option<String> {
    match &unwrap_grouped(callee).kind {
        ExprKind::Ident(name) => Some(name.clone()),
        ExprKind::Path(path) => Some(path.display_str()),
        _ => None,
    }
}

fn unwrap_grouped(mut expr: &Expr) -> &Expr {
    while let ExprKind::Grouped(inner) = &expr.kind {
        expr = inner;
    }
    expr
}

fn expr_has_control_or_call(expr: &Expr) -> bool {
    let mut complex = false;
    trout_syntax::visit::expr(expr, &mut |e| {
        if matches!(
            e.kind,
            ExprKind::Call { .. }
                | ExprKind::If { .. }
                | ExprKind::Block(_)
                | ExprKind::Return(_)
                | ExprKind::Binary { op: BinOp::Rem, .. }
        ) {
            complex = true;
        }
    });
    complex
}

#[derive(Debug, Clone)]
struct SymState {
    guards: Vec<LinIneq>,
    env: BTreeMap<String, SymVal>,
    early_return: Option<SymVal>,
}

struct SymExecCtx<'a> {
    qname: &'a str,
    spec_sig: &'a FnSig,
    impl_decl: &'a FnDecl,
    sig_env: &'a SigEnv,
    callees: &'a Callees<'a>,
    spec_hash: &'a str,
    policy: &'a VerifierPolicy,
    certify: bool,
    serial: usize,
    proven_count: usize,
    last_proven: Option<ProofStatus>,
    call_obligations: Vec<ObligationResult>,
    hard_failure: Option<ObligationResult>,
    rem_hints: Vec<(String, String)>,
}

impl SymExecCtx<'_> {
    fn next_id(&mut self) -> usize {
        let id = self.serial;
        self.serial += 1;
        id
    }

    /// Returns `true` iff `atoms` is proven unsatisfiable (and kernel-checked when `self.certify`).
    fn is_unsat_certified(&mut self, atoms: &[LinIneq], label: &str) -> bool {
        let FmResult::Unsat(weights) = solve_fourier_motzkin(atoms) else {
            return false;
        };
        if !self.certify {
            return true;
        }
        let vc = format!("(vc {label} {} #{})", self.qname, self.proven_count);
        let st = emit_and_check_farkas_cert(atoms, &weights, &vc, self.spec_hash, self.policy);
        if st.is_proven() {
            self.proven_count += 1;
            self.last_proven = Some(st);
            true
        } else {
            false
        }
    }

    fn is_entailed_certified(
        &mut self,
        guards: &[LinIneq],
        negated_goal: LinIneq,
        label: &str,
    ) -> bool {
        let mut atoms = guards.to_vec();
        atoms.push(negated_goal);
        self.is_unsat_certified(&atoms, label)
    }
}

fn sym_exec_block(
    block: &Block,
    states: Vec<SymState>,
    ctx: &mut SymExecCtx<'_>,
) -> Option<Vec<(SymState, SymVal)>> {
    let mut cur = states;
    for st in &block.stmts {
        let mut next = Vec::new();
        for s in cur {
            if s.early_return.is_some() {
                next.push(s);
                continue;
            }
            match &st.kind {
                StmtKind::Let { pattern, value, .. } => {
                    let (Pattern::Ident(name, _) | Pattern::MutIdent(name, _)) = pattern else {
                        return None;
                    };
                    let expr_outcomes = sym_exec_expr(value, s, ctx)?;
                    for (mut ns, val) in expr_outcomes {
                        if ns.early_return.is_none() {
                            ns.env.insert(name.clone(), val);
                        }
                        next.push(ns);
                    }
                }
                StmtKind::Assign { target, op, value } => {
                    let key = expr_place_key(target)?;
                    let expr_outcomes = sym_exec_expr(value, s, ctx)?;
                    for (mut ns, rhs_v) in expr_outcomes {
                        if ns.early_return.is_none() {
                            let updated = if *op == AssignOp::Eq {
                                rhs_v
                            } else {
                                let SymVal::Int(rhs_i) = rhs_v else {
                                    return None;
                                };
                                let cur_i = match ns.env.get(&key) {
                                    Some(SymVal::Int(e)) => e.clone(),
                                    Some(SymVal::Bool(_)) => return None,
                                    None => LinExpr::from_var(key.clone()),
                                };
                                SymVal::Int(match op {
                                    AssignOp::PlusEq => cur_i.add(&rhs_i)?,
                                    AssignOp::MinusEq => cur_i.sub(&rhs_i)?,
                                    AssignOp::StarEq => cur_i.mul(&rhs_i)?,
                                    AssignOp::SlashEq | AssignOp::Eq => return None,
                                })
                            };
                            ns.env.insert(key.clone(), updated);
                        }
                        next.push(ns);
                    }
                }
                StmtKind::Expr(e) => {
                    for (ns, _) in sym_exec_expr(e, s, ctx)? {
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
            if let Some(rv) = s.early_return.clone() {
                out.push((s, rv));
                continue;
            }
            for (ns, val) in sym_exec_expr(tail, s, ctx)? {
                out.push((ns, val));
            }
            if out.len() > MAX_PATHS {
                return None;
            }
        }
        Some(out)
    } else {
        Some(
            cur.into_iter()
                .map(|s| {
                    let v = s
                        .early_return
                        .clone()
                        .unwrap_or_else(|| SymVal::Int(LinExpr::from_const(0)));
                    (s, v)
                })
                .collect(),
        )
    }
}

fn sym_exec_expr(
    expr: &Expr,
    state: SymState,
    ctx: &mut SymExecCtx<'_>,
) -> Option<Vec<(SymState, SymVal)>> {
    match &expr.kind {
        ExprKind::Grouped(inner) => sym_exec_expr(inner, state, ctx),
        ExprKind::BoolLit(b) => Some(vec![(state, SymVal::Bool(BoolForm::from_const(*b)))]),
        ExprKind::IntLit(s) => Some(vec![(
            state,
            SymVal::Int(LinExpr::from_i256(I256::parse_trout_int(s)?)),
        )]),
        ExprKind::Path(p) => Some(vec![(
            state,
            SymVal::Int(LinExpr::from_i256(structured::int_const_path(p)?)),
        )]),
        ExprKind::Ident(name) => {
            let val = state
                .env
                .get(name)
                .cloned()
                .unwrap_or_else(|| SymVal::Int(LinExpr::from_var(name.clone())));
            Some(vec![(state, val)])
        }
        ExprKind::Field { .. } => {
            let key = expr_place_key(expr)?;
            let val = state
                .env
                .get(&key)
                .cloned()
                .unwrap_or_else(|| SymVal::Int(LinExpr::from_var(key)));
            Some(vec![(state, val)])
        }
        ExprKind::Return(Some(inner)) => {
            let mut out = Vec::new();
            for (mut ns, val) in sym_exec_expr(inner, state, ctx)? {
                if ns.early_return.is_none() {
                    ns.early_return = Some(val.clone());
                }
                out.push((ns, val));
            }
            Some(out)
        }
        ExprKind::Block(b) => sym_exec_block(b, vec![state], ctx),
        ExprKind::Unary {
            op: UnaryOp::Neg,
            expr: inner,
        } => {
            let mut out = Vec::new();
            for (ns, v) in sym_exec_expr(inner, state, ctx)? {
                if let Some(rv) = ns.early_return.clone() {
                    out.push((ns, rv));
                    continue;
                }
                let SymVal::Int(i) = v else { return None };
                out.push((ns, SymVal::Int(i.neg()?)));
            }
            Some(out)
        }
        ExprKind::Unary {
            op: UnaryOp::Not,
            expr: inner,
        } => {
            let mut out = Vec::new();
            for (ns, v) in sym_exec_expr(inner, state, ctx)? {
                if let Some(rv) = ns.early_return.clone() {
                    out.push((ns, rv));
                    continue;
                }
                let SymVal::Bool(bf) = v else { return None };
                out.push((ns, SymVal::Bool(bf.not())));
            }
            Some(out)
        }
        ExprKind::Unary {
            op: UnaryOp::BitNot,
            expr: inner,
        } => {
            if !matches!(
                unwrap_grouped(inner).kind,
                ExprKind::IntLit(_)
                    | ExprKind::Unary {
                        op: UnaryOp::Neg,
                        ..
                    }
            ) {
                return None;
            }
            let mut out = Vec::new();
            for (ns, v) in sym_exec_expr(inner, state, ctx)? {
                if let Some(rv) = ns.early_return.clone() {
                    out.push((ns, rv));
                    continue;
                }
                let SymVal::Int(i) = v else { return None };
                let c = i.as_const()?;
                if c.den != 1 {
                    return None;
                }
                let n = i128::try_from(c.num).ok()?;
                out.push((ns, SymVal::Int(LinExpr::from_const(!n))));
            }
            Some(out)
        }
        ExprKind::Binary {
            op: op @ (BinOp::And | BinOp::Or),
            lhs,
            rhs,
        } => {
            let rhs_complex = expr_has_control_or_call(rhs);
            let mut out = Vec::new();
            for (ls, lv) in sym_exec_expr(lhs, state, ctx)? {
                if let Some(rv) = ls.early_return.clone() {
                    out.push((ls, rv));
                    continue;
                }
                let SymVal::Bool(lb) = lv else { return None };
                if !rhs_complex {
                    for (rs, rv) in sym_exec_expr(rhs, ls, ctx)? {
                        let SymVal::Bool(rb) = rv else { return None };
                        let combined = if *op == BinOp::And {
                            lb.and(&rb)?
                        } else {
                            lb.or(&rb)?
                        };
                        out.push((rs, SymVal::Bool(combined)));
                    }
                } else if *op == BinOp::And {
                    // Short-circuit `false`: lhs false -> false without evaluating rhs.
                    for g in &lb.neg {
                        let mut st = ls.clone();
                        st.guards.extend(g.iter().cloned());
                        if !ctx.is_unsat_certified(&st.guards, "short_circuit_and_false") {
                            out.push((st, SymVal::Bool(BoolForm::from_const(false))));
                        }
                    }
                    // Continuing path: lhs true -> evaluate rhs under lhs.pos guards.
                    for g in &lb.pos {
                        let mut st = ls.clone();
                        st.guards.extend(g.iter().cloned());
                        if ctx.is_unsat_certified(&st.guards, "short_circuit_and_true") {
                            continue;
                        }
                        for (rs, rv) in sym_exec_expr(rhs, st, ctx)? {
                            if rs.early_return.is_none() && !matches!(rv, SymVal::Bool(_)) {
                                return None;
                            }
                            out.push((rs, rv));
                        }
                    }
                } else {
                    // Short-circuit `true`: lhs true -> true without evaluating rhs.
                    for g in &lb.pos {
                        let mut st = ls.clone();
                        st.guards.extend(g.iter().cloned());
                        if !ctx.is_unsat_certified(&st.guards, "short_circuit_or_true") {
                            out.push((st, SymVal::Bool(BoolForm::from_const(true))));
                        }
                    }
                    // Continuing path: lhs false -> evaluate rhs under lhs.neg guards.
                    for g in &lb.neg {
                        let mut st = ls.clone();
                        st.guards.extend(g.iter().cloned());
                        if ctx.is_unsat_certified(&st.guards, "short_circuit_or_false") {
                            continue;
                        }
                        for (rs, rv) in sym_exec_expr(rhs, st, ctx)? {
                            if rs.early_return.is_none() && !matches!(rv, SymVal::Bool(_)) {
                                return None;
                            }
                            out.push((rs, rv));
                        }
                    }
                }
                if out.len() > MAX_PATHS {
                    return None;
                }
            }
            Some(out)
        }
        ExprKind::Binary { op, lhs, rhs } => {
            let mut out = Vec::new();
            for (ls, lv) in sym_exec_expr(lhs, state, ctx)? {
                if let Some(rv) = ls.early_return.clone() {
                    out.push((ls, rv));
                    continue;
                }
                for (mut rs, rv) in sym_exec_expr(rhs, ls, ctx)? {
                    if let Some(er) = rs.early_return.clone() {
                        out.push((rs, er));
                        continue;
                    }
                    let val = match (op, lv.clone(), rv) {
                        (BinOp::Add, SymVal::Int(l), SymVal::Int(r)) => SymVal::Int(l.add(&r)?),
                        (BinOp::Sub, SymVal::Int(l), SymVal::Int(r)) => SymVal::Int(l.sub(&r)?),
                        (BinOp::Mul, SymVal::Int(l), SymVal::Int(r)) => match l.mul(&r) {
                            Some(prod) => SymVal::Int(prod),
                            None => {
                                // Sound linear sign abstraction for nonlinear multiplication:
                                // only introduce a bounded product when both operands have
                                // kernel-certified sign bounds under the current path guards.
                                let zero = LinExpr::from_const(0);
                                let l_ge0 = ctx.is_entailed_certified(
                                    &rs.guards,
                                    LinIneq::int_lt(&l, &zero)?,
                                    "mul_lhs_nonneg",
                                );
                                let r_ge0 = ctx.is_entailed_certified(
                                    &rs.guards,
                                    LinIneq::int_lt(&r, &zero)?,
                                    "mul_rhs_nonneg",
                                );
                                let l_le0 = !l_ge0
                                    && ctx.is_entailed_certified(
                                        &rs.guards,
                                        LinIneq::int_lt(&zero, &l)?,
                                        "mul_lhs_nonpos",
                                    );
                                let r_le0 = !r_ge0
                                    && ctx.is_entailed_certified(
                                        &rs.guards,
                                        LinIneq::int_lt(&zero, &r)?,
                                        "mul_rhs_nonpos",
                                    );
                                let prod = LinExpr::from_var(format!("@mul_{}", ctx.next_id()));
                                if (l_ge0 && r_ge0) || (l_le0 && r_le0) {
                                    rs.guards.push(LinIneq::le(&zero, &prod)?);
                                    SymVal::Int(prod)
                                } else if (l_ge0 && r_le0) || (l_le0 && r_ge0) {
                                    rs.guards.push(LinIneq::le(&prod, &zero)?);
                                    SymVal::Int(prod)
                                } else {
                                    return None;
                                }
                            }
                        },
                        (BinOp::Rem, SymVal::Int(l), SymVal::Int(r)) => {
                            // Sound linear abstraction of remainder: requires proving divisor > 0!
                            let div_nonpos = LinIneq::le(&r, &LinExpr::from_const(0))?;
                            if !ctx.is_entailed_certified(&rs.guards, div_nonpos, "rem_divisor_pos")
                            {
                                return None;
                            }
                            let rem_var = format!("@rem_{}", ctx.next_id());
                            let rem_e = LinExpr::from_var(rem_var.clone());
                            rs.guards.push(LinIneq::int_lt(&rem_e, &r)?);
                            rs.guards.push(LinIneq::int_lt(&r.neg()?, &rem_e)?);
                            let dividend_neg = LinIneq::int_lt(&l, &LinExpr::from_const(0))?;
                            if ctx.is_entailed_certified(
                                &rs.guards,
                                dividend_neg,
                                "rem_dividend_nonneg",
                            ) {
                                rs.guards
                                    .push(LinIneq::le(&LinExpr::from_const(0), &rem_e)?);
                                rs.guards.push(LinIneq::le(&rem_e, &l)?);
                            }
                            if let ExprKind::Ident(lhs_var) = &unwrap_grouped(lhs).kind {
                                ctx.rem_hints.push((rem_var, lhs_var.clone()));
                            }
                            SymVal::Int(rem_e)
                        }
                        (BinOp::BitAnd, SymVal::Int(l), SymVal::Int(r)) => {
                            if let (Some(cl), Some(cr)) = (l.as_const(), r.as_const())
                                && cl.den == 1
                                && cr.den == 1
                                && let (Ok(la), Ok(lb)) =
                                    (i128::try_from(cl.num), i128::try_from(cr.num))
                            {
                                SymVal::Int(LinExpr::from_const(la & lb))
                            } else {
                                let res = LinExpr::from_var(format!("@band_{}", ctx.next_id()));
                                let mut bounded = false;
                                let max_u128 = I256::from_u128(u128::MAX);
                                for c in [l.as_const(), r.as_const()].into_iter().flatten() {
                                    if c.den == 1 && !c.num.is_neg() && c.num <= max_u128 {
                                        rs.guards.push(LinIneq::le(&LinExpr::from_const(0), &res)?);
                                        rs.guards
                                            .push(LinIneq::le(&res, &LinExpr::from_i256(c.num))?);
                                        bounded = true;
                                    }
                                }
                                if !bounded {
                                    return None;
                                }
                                SymVal::Int(res)
                            }
                        }
                        (BinOp::BitOr | BinOp::BitXor, SymVal::Int(l), SymVal::Int(r)) => {
                            if let (Some(cl), Some(cr)) = (l.as_const(), r.as_const())
                                && cl.den == 1
                                && cr.den == 1
                                && let (Ok(la), Ok(lb)) =
                                    (i128::try_from(cl.num), i128::try_from(cr.num))
                            {
                                let v = if *op == BinOp::BitOr {
                                    la | lb
                                } else {
                                    la ^ lb
                                };
                                SymVal::Int(LinExpr::from_const(v))
                            } else {
                                return None;
                            }
                        }
                        (
                            BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge | BinOp::Eq | BinOp::Ne,
                            SymVal::Int(l),
                            SymVal::Int(r),
                        ) => SymVal::Bool(BoolForm::from_int_cmp(*op, &l, &r)?),
                        (BinOp::Eq, SymVal::Bool(l), SymVal::Bool(r)) => SymVal::Bool(l.iff(&r)?),
                        (BinOp::Ne, SymVal::Bool(l), SymVal::Bool(r)) => SymVal::Bool(l.xor(&r)?),
                        _ => return None,
                    };
                    out.push((rs, val));
                }
                if out.len() > MAX_PATHS {
                    return None;
                }
            }
            Some(out)
        }
        ExprKind::If {
            cond,
            then_branch,
            else_branch,
        } => {
            let mut out = Vec::new();
            for (c_state, c_val) in sym_exec_expr(cond, state, ctx)? {
                if let Some(rv) = c_state.early_return.clone() {
                    out.push((c_state, rv));
                    continue;
                }
                let SymVal::Bool(bf) = c_val else {
                    return None;
                };
                for g in &bf.pos {
                    let mut st = c_state.clone();
                    st.guards.extend(g.iter().cloned());
                    if ctx.is_unsat_certified(&st.guards, "dead_then_branch") {
                        continue;
                    }
                    out.extend(sym_exec_block(then_branch, vec![st], ctx)?);
                }
                for g in &bf.neg {
                    let mut st = c_state.clone();
                    st.guards.extend(g.iter().cloned());
                    if ctx.is_unsat_certified(&st.guards, "dead_else_branch") {
                        continue;
                    }
                    if let Some(eb) = else_branch {
                        out.extend(sym_exec_expr(eb, st, ctx)?);
                    } else {
                        out.push((st, SymVal::Int(LinExpr::from_const(0))));
                    }
                }
                if out.len() > MAX_PATHS {
                    return None;
                }
            }
            Some(out)
        }
        ExprKind::Call { callee, args } => sym_exec_call(expr.span, callee, args, state, ctx),
        _ => None,
    }
}

fn sym_exec_call(
    call_span: Span,
    callee: &Expr,
    args: &[CallArg],
    state: SymState,
    ctx: &mut SymExecCtx<'_>,
) -> Option<Vec<(SymState, SymVal)>> {
    let callee_name = direct_call_name(callee)?;
    let f = *ctx.callees.get(&callee_name)?;
    if !f.sig.generics.is_empty()
        || !f.sig.effects.is_empty()
        || f.sig.ret_type.as_ref().is_some_and(is_float_type)
        || f.sig.params.len() != args.len()
    {
        return None;
    }

    // Evaluate argument expressions left-to-right.
    let mut arg_states: Vec<(SymState, Vec<SymVal>)> =
        vec![(state, Vec::with_capacity(args.len()))];
    for arg in args {
        if arg.mode != ParamMode::In {
            return None;
        }
        let mut next = Vec::new();
        for (st, vals) in arg_states {
            if st.early_return.is_some() {
                next.push((st, vals));
                continue;
            }
            for (ns, v) in sym_exec_expr(&arg.expr, st, ctx)? {
                let mut nvals = vals.clone();
                nvals.push(v);
                next.push((ns, nvals));
            }
            if next.len() > MAX_PATHS {
                return None;
            }
        }
        arg_states = next;
    }

    let req_clauses: Vec<_> = f.requirements().collect();
    let ens_clauses: Vec<&ContractClause> = f
        .sig
        .contracts
        .iter()
        .filter(|c| c.kind == ContractKind::Ens)
        .collect();
    let ret_is_bool = f.sig.ret_type.as_ref().is_some_and(is_bool_type);
    let ret_is_unsigned = f.sig.ret_type.as_ref().is_some_and(is_unsigned_int_type);

    let mut out = Vec::new();
    for (mut st, arg_vals) in arg_states {
        if let Some(rv) = st.early_return.clone() {
            out.push((st, rv));
            continue;
        }
        let mut callee_env = BTreeMap::new();
        for (p, v) in f.sig.params.iter().zip(arg_vals) {
            let Param::Named {
                name: pname,
                mode: ParamMode::In,
                ty: ParamType::Type(ty),
                ..
            } = p
            else {
                return None;
            };
            if is_float_type(ty) {
                return None;
            }
            match (is_bool_type(ty), &v) {
                (true, SymVal::Bool(_)) | (false, SymVal::Int(_)) => {}
                _ => return None,
            }
            callee_env.insert(pname.clone(), v);
        }

        // 1. Check every `req` of the callee under caller's current path guards.
        for req in &req_clauses {
            let req_bf =
                lower_bool_form(&req.expr, &callee_env, &callee_env, None, ctx.callees, 0)?;
            let mut req_status: Option<ProofStatus> = None;
            for n_conj in &req_bf.neg {
                let mut atoms = st.guards.clone();
                atoms.extend(n_conj.iter().cloned());
                match solve_fourier_motzkin(&atoms) {
                    FmResult::Unsat(weights) => {
                        if ctx.certify {
                            let vc = format!(
                                "(vc call_req {}->{callee_name} #{})",
                                ctx.qname, ctx.proven_count
                            );
                            let status = emit_and_check_farkas_cert(
                                &atoms,
                                &weights,
                                &vc,
                                ctx.spec_hash,
                                ctx.policy,
                            );
                            if !status.is_proven() {
                                ctx.hard_failure = Some(ObligationResult {
                                    code: "V0402",
                                    kind: "call_precondition",
                                    message: format!(
                                        "Precondition of `{callee_name}` at call site: unknown."
                                    ),
                                    span: call_span,
                                    contract_span: Some(req.span),
                                    evidence: crate::tier0_evidence(&status),
                                    status,
                                });
                                return None;
                            }
                            ctx.proven_count += 1;
                            ctx.last_proven = Some(status.clone());
                            req_status = Some(status);
                        }
                    }
                    FmResult::Sat(rat_assign) => {
                        if !ctx.certify {
                            return None;
                        }
                        if let Some(ce) = validate_call_precondition_counterexample(
                            ctx.spec_sig,
                            ctx.impl_decl,
                            ctx.sig_env,
                            ctx.callees,
                            &ctx.rem_hints,
                            call_span,
                            &callee_name,
                            &req.expr,
                            &rat_assign,
                        ) {
                            ctx.hard_failure = Some(ObligationResult {
                                code: "V0101",
                                kind: "call_precondition",
                                message: format!(
                                    "Precondition of `{callee_name}` at call site: refuted."
                                ),
                                span: call_span,
                                contract_span: Some(req.span),
                                evidence: BTreeSet::new(),
                                status: ProofStatus::Refuted { counterexample: ce },
                            });
                        } else {
                            ctx.hard_failure = Some(ObligationResult {
                                code: "V0402",
                                kind: "call_precondition",
                                message: format!(
                                    "Precondition of `{callee_name}` at call site: unknown."
                                ),
                                span: call_span,
                                contract_span: Some(req.span),
                                evidence: BTreeSet::new(),
                                status: ProofStatus::Unknown {
                                    reason: UnknownReason::UnsupportedTheory,
                                    detail: format!(
                                        "path assumptions do not establish precondition of `{callee_name}`"
                                    ),
                                },
                            });
                        }
                        return None;
                    }
                    FmResult::Inconclusive => return None,
                }
            }
            if ctx.certify {
                let status = req_status.unwrap_or_else(|| {
                    crate::prove_via_alethe(
                        "(assume h1 (not (= 0 0)))\n(step t1 (= 0 0) :rule refl)\n(step t2 (cl) :rule resolution :premises (h1 t1))",
                        &Signature::default(),
                        &format!("(vc call_req {}->{callee_name} tautology)", ctx.qname),
                        ctx.spec_hash,
                        ctx.policy,
                        ProofTier::Tier0Builtin,
                    )
                });
                ctx.last_proven = Some(status.clone());
                ctx.call_obligations.push(ObligationResult {
                    code: "V0101",
                    kind: "call_precondition",
                    message: format!("Precondition of `{callee_name}` at call site: proven."),
                    span: call_span,
                    contract_span: Some(req.span),
                    evidence: crate::tier0_evidence(&status),
                    status,
                });
            }
        }

        // 2. Propagate callee's `ens` contract into the caller's symbolic state.
        if let Some(eq_rhs) = extract_ret_equiv_expr(&ens_clauses) {
            let val = if ret_is_bool {
                SymVal::Bool(lower_bool_form(
                    eq_rhs,
                    &callee_env,
                    &callee_env,
                    None,
                    ctx.callees,
                    0,
                )?)
            } else {
                SymVal::Int(lower_lin_expr_val(eq_rhs, &callee_env, &callee_env, None)?)
            };
            out.push((st, val));
            continue;
        }

        let call_var = format!("@call_{}", ctx.next_id());
        let ret_val = if ret_is_bool {
            SymVal::Bool(BoolForm::from_var(call_var))
        } else {
            let v = LinExpr::from_var(call_var);
            if ret_is_unsigned {
                st.guards.push(LinIneq::le(&LinExpr::from_const(0), &v)?);
            }
            SymVal::Int(v)
        };

        let mut branches = vec![st];
        for ens in &ens_clauses {
            let ens_bf = lower_bool_form(
                &ens.expr,
                &callee_env,
                &callee_env,
                Some(&ret_val),
                ctx.callees,
                0,
            )?;
            let mut next_branches = Vec::new();
            for br in branches {
                for g in &ens_bf.pos {
                    let mut nst = br.clone();
                    nst.guards.extend(g.iter().cloned());
                    if !ctx.is_unsat_certified(&nst.guards, "callee_ens_prune") {
                        next_branches.push(nst);
                    }
                }
                if next_branches.len() > MAX_PATHS {
                    return None;
                }
            }
            branches = next_branches;
        }
        for br in branches {
            out.push((br, ret_val.clone()));
        }
        if out.len() > MAX_PATHS {
            return None;
        }
    }
    Some(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConcreteVal {
    Int(I256),
    Bool(bool),
    // Only materialized while replaying the named target in ConcreteCheck::Call.
    CheckedCallback,
}

impl ConcreteVal {
    fn display(self) -> String {
        match self {
            Self::Int(n) => n.to_string(),
            Self::Bool(b) => b.to_string(),
            Self::CheckedCallback => "<callback>".into(),
        }
    }
}

enum ConcreteCheck<'a> {
    Call {
        span: Span,
        callee: &'a str,
        req: &'a Expr,
        violated: bool,
    },
    Arithmetic {
        span: Span,
        result: Option<I256>,
    },
    ZeroDivisor {
        span: Span,
        reached: bool,
    },
}

impl ConcreteCheck<'_> {
    fn observe(&mut self, at: Span, value: ConcreteVal) {
        if let Self::Arithmetic { span, result } = self
            && *span == at
            && let ConcreteVal::Int(n) = value
        {
            *result = Some(n);
        }
    }
}

fn build_concrete_candidates(
    sig_env: &SigEnv,
    rat_assign: &BTreeMap<String, Rat>,
    rem_hints: &[(String, String)],
) -> Vec<BTreeMap<String, ConcreteVal>> {
    let mut base: BTreeMap<String, ConcreteVal> = BTreeMap::new();
    let mut int_keys: Vec<String> = Vec::new();

    for name in &sig_env.param_names {
        if sig_env.bool_params.contains(name) {
            let b = rat_assign
                .get(name)
                .is_some_and(|r| r.cmp_rat(Rat::ONE) != Some(Ordering::Less));
            base.insert(name.clone(), ConcreteVal::Bool(b));
        } else {
            let raw = rat_assign.get(name).map_or(I256::ZERO, |r| r.floor_i256());
            let v = if sig_env.unsigned_params.contains(name) {
                raw.max(I256::ZERO)
            } else {
                raw
            };
            base.insert(name.clone(), ConcreteVal::Int(v));
            int_keys.push(name.clone());
        }
    }
    for (k, r) in rat_assign {
        if k.starts_with('@') || base.contains_key(k) {
            continue;
        }
        base.insert(k.clone(), ConcreteVal::Int(r.floor_i256()));
        int_keys.push(k.clone());
    }

    let mut candidates = vec![base.clone()];

    // Also try ceil rounding for every non-integer coordinate.
    let mut ceil_map = base.clone();
    for k in &int_keys {
        if let Some(r) = rat_assign.get(k) {
            let mut v = r.ceil_i256();
            if sig_env.unsigned_params.contains(k) {
                v = v.max(I256::ZERO);
            }
            ceil_map.insert(k.clone(), ConcreteVal::Int(v));
        }
    }
    if ceil_map != base {
        candidates.push(ceil_map);
    }

    // Apply remainder hints (`dividend = rem_val` satisfies `rem_val % limit == rem_val`).
    for (rem_var, lhs_var) in rem_hints {
        if let Some(r) = rat_assign.get(rem_var)
            && base.contains_key(lhs_var)
        {
            let mut c = base.clone();
            let v = if sig_env.unsigned_params.contains(lhs_var) {
                r.floor_i256().max(I256::ZERO)
            } else {
                r.floor_i256()
            };
            c.insert(lhs_var.clone(), ConcreteVal::Int(v));
            candidates.push(c);
        }
    }

    // Small ±1 integer neighborhood probes.
    for k in &int_keys {
        for delta in [I256::ONE.neg(), I256::ONE] {
            let mut c = base.clone();
            if let Some(ConcreteVal::Int(v)) = c.get_mut(k) {
                let Some(next) = v.checked_add(delta) else {
                    continue;
                };
                if sig_env.unsigned_params.contains(k) && next.is_neg() {
                    continue;
                }
                *v = next;
            }
            candidates.push(c);
        }
    }

    candidates
}

/// Independent concrete evaluator validating candidate integer/boolean counterexamples directly
/// against the parsed AST `req`, function body, and `ens` clauses (zero spurious counterexamples!).
fn validate_concrete_counterexample(
    spec_sig: &FnSig,
    impl_decl: &FnDecl,
    sig_env: &SigEnv,
    callees: &Callees<'_>,
    rem_hints: &[(String, String)],
    ens_expr: &Expr,
    rat_assign: &BTreeMap<String, Rat>,
) -> Option<ValidatedCounterexample> {
    for cand in build_concrete_candidates(sig_env, rat_assign, rem_hints) {
        if let Some(ce) = eval_concrete_witness(spec_sig, impl_decl, callees, ens_expr, &cand) {
            return Some(ce);
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn validate_call_precondition_counterexample(
    spec_sig: &FnSig,
    impl_decl: &FnDecl,
    sig_env: &SigEnv,
    callees: &Callees<'_>,
    rem_hints: &[(String, String)],
    call_span: Span,
    callee_name: &str,
    req_expr: &Expr,
    rat_assign: &BTreeMap<String, Rat>,
) -> Option<ValidatedCounterexample> {
    for cand in build_concrete_candidates(sig_env, rat_assign, rem_hints) {
        // 1. Verify every caller `req` holds on `cand`.
        let reqs_ok = spec_sig
            .contracts
            .iter()
            .filter(|c| c.kind == ContractKind::Req)
            .all(|c| eval_concrete_bool(&c.expr, &cand, &cand, None, callees, 0) == Some(true));
        if !reqs_ok {
            continue;
        }
        // 2. Execute caller body and observe whether `call_span` is reached with `req_expr == false`.
        let mut post = cand.clone();
        let mut check = ConcreteCheck::Call {
            span: call_span,
            callee: callee_name,
            req: req_expr,
            violated: false,
        };
        let _ = eval_block_concrete(&impl_decl.body, &mut post, callees, 0, Some(&mut check));
        if matches!(check, ConcreteCheck::Call { violated: true, .. }) {
            let inputs = cand.iter().map(|(k, v)| (k.clone(), v.display())).collect();
            return Some(ValidatedCounterexample {
                validated: true,
                inputs,
                observed: BTreeMap::from([("precondition".into(), "false".into())]),
                expected: BTreeMap::from([("precondition".into(), "true".into())]),
            });
        }
    }
    None
}

fn eval_concrete_witness(
    spec_sig: &FnSig,
    impl_decl: &FnDecl,
    callees: &Callees<'_>,
    ens_expr: &Expr,
    init_vals: &BTreeMap<String, ConcreteVal>,
) -> Option<ValidatedCounterexample> {
    // 1. Verify EVERY `req` holds on `init_vals`
    for c in &spec_sig.contracts {
        if c.kind == ContractKind::Req
            && eval_concrete_bool(&c.expr, init_vals, init_vals, None, callees, 0) != Some(true)
        {
            return None;
        }
    }

    // 2. Execute function body on a mutable copy of `init_vals`
    let mut post_vals = init_vals.clone();
    let (ret, _) = eval_block_concrete(&impl_decl.body, &mut post_vals, callees, 0, None)?;

    // 3. Verify `ens_expr` evaluates strictly to `false`!
    if eval_concrete_bool(ens_expr, &post_vals, init_vals, Some(ret), callees, 0) == Some(false) {
        let mut inputs = BTreeMap::new();
        for (k, v) in init_vals {
            inputs.insert(k.clone(), v.display());
        }
        let mut observed = BTreeMap::new();
        observed.insert("ret".into(), ret.display());
        for (k, v) in &post_vals {
            if init_vals.get(k) != Some(v) {
                observed.insert(k.clone(), v.display());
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

/// Compatibility wrapper used by `vc_gen::structured::terms::validate_call`.
fn eval_bool_ast(
    expr: &Expr,
    env: &BTreeMap<String, I256>,
    old_env: &BTreeMap<String, I256>,
    ret: Option<I256>,
) -> Option<bool> {
    let c_env: BTreeMap<String, ConcreteVal> = env
        .iter()
        .map(|(k, &v)| (k.clone(), ConcreteVal::Int(v)))
        .collect();
    let c_old: BTreeMap<String, ConcreteVal> = old_env
        .iter()
        .map(|(k, &v)| (k.clone(), ConcreteVal::Int(v)))
        .collect();
    let no_callees = Callees::default();
    eval_concrete_bool(
        expr,
        &c_env,
        &c_old,
        ret.map(ConcreteVal::Int),
        &no_callees,
        0,
    )
}

fn eval_concrete_bool(
    expr: &Expr,
    env: &BTreeMap<String, ConcreteVal>,
    old_env: &BTreeMap<String, ConcreteVal>,
    ret: Option<ConcreteVal>,
    callees: &Callees<'_>,
    depth: usize,
) -> Option<bool> {
    match eval_concrete_pure(expr, env, old_env, ret, callees, depth)? {
        ConcreteVal::Bool(b) => Some(b),
        ConcreteVal::Int(_) | ConcreteVal::CheckedCallback => None,
    }
}

fn eval_concrete_pure(
    expr: &Expr,
    env: &BTreeMap<String, ConcreteVal>,
    old_env: &BTreeMap<String, ConcreteVal>,
    ret: Option<ConcreteVal>,
    callees: &Callees<'_>,
    depth: usize,
) -> Option<ConcreteVal> {
    match &expr.kind {
        ExprKind::IntLit(s) => Some(ConcreteVal::Int(I256::parse_trout_int(s)?)),
        ExprKind::Path(p) => Some(ConcreteVal::Int(structured::int_const_path(p)?)),
        ExprKind::BoolLit(b) => Some(ConcreteVal::Bool(*b)),
        ExprKind::Grouped(inner) => eval_concrete_pure(inner, env, old_env, ret, callees, depth),
        ExprKind::Block(b) if b.stmts.is_empty() => {
            eval_concrete_pure(b.tail.as_deref()?, env, old_env, ret, callees, depth)
        }
        ExprKind::Cast { expr, ty } => {
            let TypeKind::Named { path, .. } = &ty.kind else {
                return None;
            };
            let (lo, hi) = structured::integer_limits(path.last_ident())?;
            let value = eval_concrete_pure(expr, env, old_env, ret, callees, depth)?;
            matches!(value, ConcreteVal::Int(n) if (lo..=hi).contains(&n)).then_some(value)
        }
        ExprKind::Old(inner) => eval_concrete_pure(inner, old_env, old_env, None, callees, depth),
        ExprKind::Ident(n) => {
            if n == "ret" {
                return ret;
            }
            env.get(n).copied()
        }
        ExprKind::Field { .. } => env.get(&expr_place_key(expr)?).copied(),
        ExprKind::Unary { op, expr: inner } => eval_concrete_unary(
            *op,
            eval_concrete_pure(inner, env, old_env, ret, callees, depth)?,
        ),
        ExprKind::Binary {
            op: BinOp::And,
            lhs,
            rhs,
        } => {
            let l = eval_concrete_bool(lhs, env, old_env, ret, callees, depth)?;
            Some(ConcreteVal::Bool(
                l && eval_concrete_bool(rhs, env, old_env, ret, callees, depth)?,
            ))
        }
        ExprKind::Binary {
            op: BinOp::Or,
            lhs,
            rhs,
        } => {
            let l = eval_concrete_bool(lhs, env, old_env, ret, callees, depth)?;
            Some(ConcreteVal::Bool(
                l || eval_concrete_bool(rhs, env, old_env, ret, callees, depth)?,
            ))
        }
        ExprKind::Binary { op, lhs, rhs } => {
            let l = eval_concrete_pure(lhs, env, old_env, ret, callees, depth)?;
            let r = eval_concrete_pure(rhs, env, old_env, ret, callees, depth)?;
            eval_concrete_binop(*op, l, r)
        }
        ExprKind::If {
            cond,
            then_branch,
            else_branch,
        } => {
            if !then_branch.stmts.is_empty() {
                return None;
            }
            let c = eval_concrete_bool(cond, env, old_env, ret, callees, depth)?;
            if c {
                eval_concrete_pure(
                    then_branch.tail.as_deref()?,
                    env,
                    old_env,
                    ret,
                    callees,
                    depth,
                )
            } else {
                eval_concrete_pure(else_branch.as_deref()?, env, old_env, ret, callees, depth)
            }
        }
        ExprKind::Call { callee, args } if depth < 8 => {
            if let ExprKind::Field { target, name } = &callee.kind
                && name == "remaining"
                && args.is_empty()
            {
                return env
                    .get(&format!("{}.remaining", expr_place_key(target)?))
                    .copied();
            }
            if let ExprKind::Bracket { target, items } = &callee.kind
                && matches!(&target.kind, ExprKind::Ident(n) if n == "layout_of")
                && let [arg] = args.as_slice()
            {
                let ConcreteVal::Int(n) =
                    eval_concrete_pure(&arg.expr, env, old_env, ret, callees, depth)?
                else {
                    return None;
                };
                let bytes = trout_check::layout_of_slice(
                    structured::pool::element(items)?,
                    u64::try_from(n).ok()?,
                )?;
                return Some(ConcreteVal::Int(I256::from_u128(bytes.into())));
            }
            let name = direct_call_name(callee)?;
            let f = *callees.get(&name)?;
            if f.sig.params.len() != args.len() {
                return None;
            }
            let mut cenv = BTreeMap::new();
            for (p, a) in f.sig.params.iter().zip(args.iter()) {
                let Param::Named { name: pname, .. } = p else {
                    return None;
                };
                let v = eval_concrete_pure(&a.expr, env, old_env, ret, callees, depth)?;
                cenv.insert(pname.clone(), v);
            }
            let (v, _) = eval_block_concrete(f.body?, &mut cenv, callees, depth + 1, None)?;
            Some(v)
        }
        _ => None,
    }
}

fn eval_concrete_unary(op: UnaryOp, v: ConcreteVal) -> Option<ConcreteVal> {
    match (op, v) {
        (UnaryOp::Neg, ConcreteVal::Int(n)) => Some(ConcreteVal::Int(n.neg())),
        (UnaryOp::Not, ConcreteVal::Bool(b)) => Some(ConcreteVal::Bool(!b)),
        (UnaryOp::BitNot, ConcreteVal::Int(n)) => {
            Some(ConcreteVal::Int(n.neg().checked_sub(I256::ONE)?))
        }
        _ => None,
    }
}

fn eval_concrete_binop(op: BinOp, l: ConcreteVal, r: ConcreteVal) -> Option<ConcreteVal> {
    match (op, l, r) {
        (BinOp::Add, ConcreteVal::Int(a), ConcreteVal::Int(b)) => {
            Some(ConcreteVal::Int(a.checked_add(b)?))
        }
        (BinOp::Sub, ConcreteVal::Int(a), ConcreteVal::Int(b)) => {
            Some(ConcreteVal::Int(a.checked_sub(b)?))
        }
        (BinOp::Mul, ConcreteVal::Int(a), ConcreteVal::Int(b)) => {
            Some(ConcreteVal::Int(a.checked_mul(b)?))
        }
        (BinOp::Div, ConcreteVal::Int(a), ConcreteVal::Int(b)) if !b.is_zero() => {
            Some(ConcreteVal::Int(a.checked_div(b)?))
        }
        (BinOp::Rem, ConcreteVal::Int(a), ConcreteVal::Int(b)) if !b.is_zero() => {
            Some(ConcreteVal::Int(a.checked_rem(b)?))
        }
        (BinOp::BitAnd, ConcreteVal::Int(a), ConcreteVal::Int(b)) => {
            if let (Ok(la), Ok(lb)) = (i128::try_from(a), i128::try_from(b)) {
                Some(ConcreteVal::Int(I256::from_i128(la & lb)))
            } else if let (Ok(la), Ok(lb)) = (u128::try_from(a), u128::try_from(b)) {
                Some(ConcreteVal::Int(I256::from_u128(la & lb)))
            } else {
                None
            }
        }
        (BinOp::BitOr, ConcreteVal::Int(a), ConcreteVal::Int(b)) => {
            if let (Ok(la), Ok(lb)) = (i128::try_from(a), i128::try_from(b)) {
                Some(ConcreteVal::Int(I256::from_i128(la | lb)))
            } else if let (Ok(la), Ok(lb)) = (u128::try_from(a), u128::try_from(b)) {
                Some(ConcreteVal::Int(I256::from_u128(la | lb)))
            } else {
                None
            }
        }
        (BinOp::BitXor, ConcreteVal::Int(a), ConcreteVal::Int(b)) => {
            if let (Ok(la), Ok(lb)) = (i128::try_from(a), i128::try_from(b)) {
                Some(ConcreteVal::Int(I256::from_i128(la ^ lb)))
            } else if let (Ok(la), Ok(lb)) = (u128::try_from(a), u128::try_from(b)) {
                Some(ConcreteVal::Int(I256::from_u128(la ^ lb)))
            } else {
                None
            }
        }
        (BinOp::Shl, ConcreteVal::Int(a), ConcreteVal::Int(b))
            if let Ok(sh) = u64::try_from(b)
                && sh < 128 =>
        {
            if let Ok(la) = i128::try_from(a) {
                Some(ConcreteVal::Int(I256::from_i128(
                    la.wrapping_shl(sh as u32),
                )))
            } else if let Ok(la) = u128::try_from(a) {
                Some(ConcreteVal::Int(I256::from_u128(
                    la.wrapping_shl(sh as u32),
                )))
            } else {
                None
            }
        }
        (BinOp::Shr, ConcreteVal::Int(a), ConcreteVal::Int(b))
            if let Ok(sh) = u64::try_from(b)
                && sh < 128 =>
        {
            if let Ok(la) = i128::try_from(a) {
                Some(ConcreteVal::Int(I256::from_i128(
                    la.wrapping_shr(sh as u32),
                )))
            } else if let Ok(la) = u128::try_from(a) {
                Some(ConcreteVal::Int(I256::from_u128(
                    la.wrapping_shr(sh as u32),
                )))
            } else {
                None
            }
        }
        (BinOp::Eq, ConcreteVal::Int(a), ConcreteVal::Int(b)) => Some(ConcreteVal::Bool(a == b)),
        (BinOp::Ne, ConcreteVal::Int(a), ConcreteVal::Int(b)) => Some(ConcreteVal::Bool(a != b)),
        (BinOp::Lt, ConcreteVal::Int(a), ConcreteVal::Int(b)) => Some(ConcreteVal::Bool(a < b)),
        (BinOp::Le, ConcreteVal::Int(a), ConcreteVal::Int(b)) => Some(ConcreteVal::Bool(a <= b)),
        (BinOp::Gt, ConcreteVal::Int(a), ConcreteVal::Int(b)) => Some(ConcreteVal::Bool(a > b)),
        (BinOp::Ge, ConcreteVal::Int(a), ConcreteVal::Int(b)) => Some(ConcreteVal::Bool(a >= b)),
        (BinOp::Eq, ConcreteVal::Bool(a), ConcreteVal::Bool(b)) => Some(ConcreteVal::Bool(a == b)),
        (BinOp::Ne, ConcreteVal::Bool(a), ConcreteVal::Bool(b)) => Some(ConcreteVal::Bool(a != b)),
        _ => None,
    }
}

fn eval_block_concrete(
    block: &Block,
    env: &mut BTreeMap<String, ConcreteVal>,
    callees: &Callees<'_>,
    depth: usize,
    mut call_check: Option<&mut ConcreteCheck<'_>>,
) -> Option<(ConcreteVal, bool)> {
    for st in &block.stmts {
        match &st.kind {
            StmtKind::Let { pattern, value, .. } => {
                if let Pattern::Ident(n, _) = pattern
                    && let Some(ConcreteCheck::Call { callee, .. }) = call_check.as_deref()
                    && let Some(target) =
                        direct_call_name(structured::forwarded_target(value).unwrap_or(value))
                    && target == *callee
                    && !env.contains_key(&target)
                {
                    env.insert(n.clone(), ConcreteVal::CheckedCallback);
                    continue;
                }
                let (v, early) =
                    eval_expr_concrete(value, env, callees, depth, call_check.as_deref_mut())?;
                if early {
                    return Some((v, true));
                }
                match pattern {
                    Pattern::Ident(n, _) | Pattern::MutIdent(n, _) => {
                        env.insert(n.clone(), v);
                    }
                    Pattern::Wildcard(_) => {}
                    _ => return None,
                }
            }
            StmtKind::Assign { target, op, value } => {
                let key = expr_place_key(target)?;
                let (rhs, early) =
                    eval_expr_concrete(value, env, callees, depth, call_check.as_deref_mut())?;
                if early {
                    return Some((rhs, true));
                }
                let upd = if *op == AssignOp::Eq {
                    rhs
                } else {
                    let ConcreteVal::Int(r) = rhs else {
                        return None;
                    };
                    let cur = match env.get(&key).copied() {
                        Some(ConcreteVal::Int(c)) => c,
                        None => I256::ZERO,
                        Some(ConcreteVal::Bool(_) | ConcreteVal::CheckedCallback) => return None,
                    };
                    ConcreteVal::Int(match op {
                        AssignOp::PlusEq => cur.checked_add(r)?,
                        AssignOp::MinusEq => cur.checked_sub(r)?,
                        AssignOp::StarEq => cur.checked_mul(r)?,
                        AssignOp::SlashEq if !r.is_zero() => cur.checked_div(r)?,
                        AssignOp::SlashEq | AssignOp::Eq => return None,
                    })
                };
                if *op != AssignOp::Eq
                    && let Some(check) = call_check.as_deref_mut()
                {
                    check.observe(target.span, upd);
                }
                env.insert(key, upd);
            }
            StmtKind::Expr(e) => {
                let (v, early) =
                    eval_expr_concrete(e, env, callees, depth, call_check.as_deref_mut())?;
                if early {
                    return Some((v, true));
                }
            }
            StmtKind::Pool { .. } => return None,
        }
    }
    if let Some(tail) = &block.tail {
        eval_expr_concrete(tail, env, callees, depth, call_check)
    } else {
        Some((ConcreteVal::Int(I256::ZERO), false))
    }
}

fn eval_expr_concrete(
    expr: &Expr,
    env: &mut BTreeMap<String, ConcreteVal>,
    callees: &Callees<'_>,
    depth: usize,
    mut call_check: Option<&mut ConcreteCheck<'_>>,
) -> Option<(ConcreteVal, bool)> {
    match &expr.kind {
        ExprKind::Grouped(inner) => eval_expr_concrete(inner, env, callees, depth, call_check),
        ExprKind::Return(Some(inner)) => {
            let (v, _) = eval_expr_concrete(inner, env, callees, depth, call_check)?;
            Some((v, true))
        }
        ExprKind::Block(b) => eval_block_concrete(b, env, callees, depth, call_check),
        ExprKind::For {
            var, iter, body, ..
        } => {
            let ExprKind::Binary {
                op: BinOp::Range,
                lhs,
                rhs,
            } = &iter.kind
            else {
                return None;
            };
            let ConcreteVal::Int(lo) = eval_concrete_pure(lhs, env, env, None, callees, depth)?
            else {
                return None;
            };
            let ConcreteVal::Int(hi) = eval_concrete_pure(rhs, env, env, None, callees, depth)?
            else {
                return None;
            };
            // A replay may observe an early failure in a long range. A
            // partially executed loop can never witness a later statement.
            let mut nested = false;
            trout_syntax::visit::block(body, &mut |e| {
                nested |= matches!(e.kind, ExprKind::For { .. })
            });
            if depth != 0 || nested || env.contains_key(var) {
                return None;
            }
            let outer: BTreeSet<_> = env.keys().cloned().collect();
            let mut cur = lo;
            let mut step = 0usize;
            while cur < hi {
                if step == MAX_PATHS {
                    return None;
                }
                env.insert(var.clone(), ConcreteVal::Int(cur));
                let (v, returned) =
                    eval_block_concrete(body, env, callees, depth, call_check.as_deref_mut())?;
                env.retain(|name, _| outer.contains(name));
                if returned {
                    return Some((v, true));
                }
                cur = cur.checked_add(I256::ONE)?;
                step += 1;
            }
            Some((ConcreteVal::Int(I256::ZERO), false))
        }
        ExprKind::Match { scrutinee, arms } => {
            let (value, early) =
                eval_expr_concrete(scrutinee, env, callees, depth, call_check.as_deref_mut())?;
            if early {
                return Some((value, true));
            }
            for arm in arms {
                let hit = match (&arm.pattern, value) {
                    (Pattern::IntLit(n, _), ConcreteVal::Int(v)) => I256::parse_trout_int(n)? == v,
                    (Pattern::BoolLit(b, _), ConcreteVal::Bool(v)) => *b == v,
                    (Pattern::Wildcard(_), _) => true,
                    _ => return None,
                };
                if hit {
                    return eval_expr_concrete(&arm.body, env, callees, depth, call_check);
                }
            }
            None
        }
        ExprKind::If {
            cond,
            then_branch,
            else_branch,
        } => {
            let (cv, early) =
                eval_expr_concrete(cond, env, callees, depth, call_check.as_deref_mut())?;
            if early {
                return Some((cv, true));
            }
            let ConcreteVal::Bool(c) = cv else {
                return None;
            };
            if c {
                eval_block_concrete(then_branch, env, callees, depth, call_check)
            } else if let Some(eb) = else_branch {
                eval_expr_concrete(eb, env, callees, depth, call_check)
            } else {
                Some((ConcreteVal::Int(I256::ZERO), false))
            }
        }
        ExprKind::Unary { op, expr: inner } => {
            let (v, early) =
                eval_expr_concrete(inner, env, callees, depth, call_check.as_deref_mut())?;
            if early {
                return Some((v, true));
            }
            let result = eval_concrete_unary(*op, v)?;
            if let Some(check) = call_check {
                check.observe(expr.span, result);
            }
            Some((result, false))
        }
        ExprKind::Binary {
            op: op @ (BinOp::And | BinOp::Or),
            lhs,
            rhs,
        } => {
            let (lv, early) =
                eval_expr_concrete(lhs, env, callees, depth, call_check.as_deref_mut())?;
            if early {
                return Some((lv, true));
            }
            let ConcreteVal::Bool(lb) = lv else {
                return None;
            };
            if (*op == BinOp::And && !lb) || (*op == BinOp::Or && lb) {
                return Some((ConcreteVal::Bool(lb), false));
            }
            eval_expr_concrete(rhs, env, callees, depth, call_check)
        }
        ExprKind::Binary { op, lhs, rhs } => {
            let (lv, early) =
                eval_expr_concrete(lhs, env, callees, depth, call_check.as_deref_mut())?;
            if early {
                return Some((lv, true));
            }
            let (rv, early_r) =
                eval_expr_concrete(rhs, env, callees, depth, call_check.as_deref_mut())?;
            if early_r {
                return Some((rv, true));
            }
            if matches!(op, BinOp::Div | BinOp::Rem)
                && rv == ConcreteVal::Int(I256::ZERO)
                && let Some(ConcreteCheck::ZeroDivisor { span, reached }) =
                    call_check.as_deref_mut()
                && *span == expr.span
            {
                *reached = true;
            }
            let result = eval_concrete_binop(*op, lv, rv)?;
            if let Some(check) = call_check {
                check.observe(expr.span, result);
            }
            Some((result, false))
        }
        ExprKind::Call { callee, args } if depth < 8 => {
            let mut cenv = BTreeMap::new();
            let target = structured::call_target(callee).0;
            let (name, f, params) = if let ExprKind::Field { target, name } = &target.kind {
                // For a method precondition, replay the receiver at the exact
                // call site using its concrete fields, including untouched ones.
                if let Some(ConcreteCheck::Call { span, callee, .. }) = call_check.as_deref()
                    && *span == expr.span
                    && callee.rsplit_once("::")?.1 == name
                {
                    let f = callees.methods.get(*callee)?;
                    let prefix = format!("{}.", expr_place_key(target)?);
                    for (key, &v) in env.iter() {
                        if let Some(field) = key.strip_prefix(&prefix) {
                            cenv.insert(format!("self.{field}"), v);
                        }
                    }
                    (callee.to_string(), f, f.sig.params.get(1..)?)
                } else {
                    return Some((
                        eval_concrete_pure(expr, env, env, None, callees, depth)?,
                        false,
                    ));
                }
            } else {
                let mut name = direct_call_name(target)?;
                if let Some(ConcreteVal::CheckedCallback) = env.get(&name) {
                    let Some(ConcreteCheck::Call { callee, .. }) = call_check.as_deref() else {
                        return None;
                    };
                    name = callee.to_string();
                }
                let f = callees.get(&name)?;
                (name, f, f.sig.params.as_slice())
            };
            if params.len() != args.len() {
                return None;
            }
            for (p, a) in params.iter().zip(args.iter()) {
                let Param::Named {
                    name: pname, ty, ..
                } = p
                else {
                    return None;
                };
                if matches!(ty, ParamType::StackPool) {
                    let key = format!("{}.remaining", expr_place_key(&a.expr)?);
                    cenv.insert(format!("{pname}.remaining"), *env.get(&key)?);
                    continue;
                }
                let (v, early) =
                    eval_expr_concrete(&a.expr, env, callees, depth, call_check.as_deref_mut())?;
                if early {
                    return Some((v, true));
                }
                cenv.insert(pname.clone(), v);
            }
            if let Some(ConcreteCheck::Call {
                span,
                callee,
                req,
                violated,
            }) = call_check
                && *span == expr.span
                && *callee == name
                && eval_concrete_bool(req, &cenv, &cenv, None, callees, depth + 1) == Some(false)
            {
                *violated = true;
            }
            // We can replay entry conditions, but cannot carry an old pool
            // capacity or any other mutable argument past the call.
            if args.iter().any(|a| a.mode != ParamMode::In) {
                return None;
            }
            let (v, _) = eval_block_concrete(f.body?, &mut cenv, callees, depth + 1, None)?;
            Some((v, false))
        }
        _ => Some((
            eval_concrete_pure(expr, env, env, None, callees, depth)?,
            false,
        )),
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
    // Every Fourier-Motzkin variable is an `Int` constant.
    let sig = crate::int_signature(atoms.iter().flat_map(|a| a.lhs.terms.keys().cloned()));
    let cache_key = compute_proof_cache_key(&ProofCacheKeyInput {
        regenerated_vc_sexpr: vc_label,
        target_arith_profile: TARGET_ARITH_PROFILE,
        transitive_def_hashes: &[spec_hash.to_string()],
        verifier_policy: &policy.canonical_str(),
    });
    match check_alethe_proof(&cert_src, &sig) {
        Ok(checked) => ProofStatus::Proven {
            cert_hash: checked.cert_hash,
            tier: ProofTier::Tier0Builtin,
            cache_key,
        },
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

    let sig_env = seed_sig_env(spec_sig)?;
    let no_callees = Callees::default();
    let mut req_dnf: Vec<Vec<LinIneq>> = vec![sig_env.type_guards.clone()];
    for c in &spec_sig.contracts {
        if c.kind == ContractKind::Req {
            let bf = lower_bool_form(
                &c.expr,
                &sig_env.init_env,
                &sig_env.init_env,
                None,
                &no_callees,
                0,
            )?;
            req_dnf = dnf_and(&req_dnf, &bf.pos)?;
        }
    }

    let policy = VerifierPolicy::default();
    let mut scripts = Vec::new();
    for r_conj in &req_dnf {
        let mut ctx = SymExecCtx {
            qname: &spec_sig.name,
            spec_sig,
            impl_decl,
            sig_env: &sig_env,
            callees: &no_callees,
            spec_hash: "",
            policy: &policy,
            certify: false,
            serial: 0,
            proven_count: 0,
            last_proven: None,
            call_obligations: Vec::new(),
            hard_failure: None,
            rem_hints: Vec::new(),
        };
        let paths = sym_exec_block(
            &impl_decl.body,
            vec![SymState {
                guards: r_conj.clone(),
                env: sig_env.init_env.clone(),
                early_return: None,
            }],
            &mut ctx,
        )?;
        for (p, ret_v) in &paths {
            for ens in &ens_clauses {
                let ens_bf = lower_bool_form(
                    &ens.expr,
                    &p.env,
                    &sig_env.init_env,
                    Some(ret_v),
                    &no_callees,
                    0,
                )?;
                for n_conj in &ens_bf.neg {
                    let mut atoms = p.guards.clone();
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
    verify_general_fn_with_callees(
        qname,
        spec_sig,
        impl_decl,
        &Callees::default(),
        spec_hash,
        policy,
    )
}

/// General AST-to-SMT symbolic verifier with workspace callee lookup for call-site
/// precondition verification and proved boolean predicate propagation.
pub(crate) fn verify_general_fn_with_callees(
    qname: &str,
    spec_sig: &FnSig,
    impl_decl: &FnDecl,
    callees: &Callees<'_>,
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

    let sig_env = seed_sig_env(spec_sig)?;
    let mut req_dnf: Vec<Vec<LinIneq>> = vec![sig_env.type_guards.clone()];
    for c in &spec_sig.contracts {
        if c.kind == ContractKind::Req {
            let bf = lower_bool_form(
                &c.expr,
                &sig_env.init_env,
                &sig_env.init_env,
                None,
                callees,
                0,
            )?;
            req_dnf = dnf_and(&req_dnf, &bf.pos)?;
        }
    }

    let mut ctx = SymExecCtx {
        qname,
        spec_sig,
        impl_decl,
        sig_env: &sig_env,
        callees,
        spec_hash,
        policy,
        certify: true,
        serial: 0,
        proven_count: 0,
        last_proven: None,
        call_obligations: Vec::new(),
        hard_failure: None,
        rem_hints: Vec::new(),
    };

    let mut obligations = Vec::new();
    // The sources of the postcondition's path VC proofs.
    let mut evidence = BTreeSet::new();
    let mut all_paths: Vec<(SymState, SymVal)> = Vec::new();
    for r_conj in &req_dnf {
        let Some(paths) = sym_exec_block(
            &impl_decl.body,
            vec![SymState {
                guards: r_conj.clone(),
                env: sig_env.init_env.clone(),
                early_return: None,
            }],
            &mut ctx,
        ) else {
            if let Some(fail_ob) = ctx.hard_failure.take() {
                obligations.extend(ctx.call_obligations);
                obligations.push(fail_ob);
                return Some(obligations);
            }
            return None;
        };
        all_paths.extend(paths);
    }

    obligations.extend(std::mem::take(&mut ctx.call_obligations));

    for ens in &ens_clauses {
        for (p, ret_v) in &all_paths {
            let ens_bf = lower_bool_form(
                &ens.expr,
                &p.env,
                &sig_env.init_env,
                Some(ret_v),
                callees,
                0,
            )?;
            for n_conj in &ens_bf.neg {
                let mut atoms = p.guards.clone();
                atoms.extend(n_conj.iter().cloned());

                match solve_fourier_motzkin(&atoms) {
                    FmResult::Unsat(weights) => {
                        let vc_label = format!("(vc general_post {qname} #{})", ctx.proven_count);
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
                                evidence: crate::tier0_evidence(&status),
                                status,
                            });
                            return Some(obligations);
                        }
                        evidence.insert(ProofEvidence::Tier0);
                        ctx.proven_count += 1;
                        ctx.last_proven = Some(status);
                    }
                    FmResult::Sat(rat_assign) => {
                        if let Some(ce) = validate_concrete_counterexample(
                            spec_sig,
                            impl_decl,
                            &sig_env,
                            callees,
                            &ctx.rem_hints,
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
                                evidence: BTreeSet::new(),
                                status: ProofStatus::Refuted { counterexample: ce },
                            });
                            return Some(obligations);
                        }
                        // Rational SAT point had no integer counterexample: escalate the monic
                        // VC to Tier 1 (bundled evidence or local cvc5), else honest Unknown!
                        if tier1_available()
                            && let Some(smt) = format_monic_qflra_vc(qname, &atoms)
                        {
                            let (t1, source) = prove_tier1(&smt, spec_hash, policy);
                            if let Some(source) = source {
                                evidence.insert(source);
                                ctx.proven_count += 1;
                                ctx.last_proven = Some(t1);
                                continue;
                            }
                            if let ProofStatus::Unknown {
                                reason:
                                    UnknownReason::CertificateInvalid
                                    | UnknownReason::CertificateHoleRejected,
                                ..
                            } = t1
                            {
                                obligations.push(ObligationResult {
                                    code: "V0402",
                                    kind: "certificate_check_failed",
                                    message: format!(
                                        "Tier 1 certificate failed the obligation check for `{qname}`."
                                    ),
                                    span: impl_decl.sig.span,
                                    contract_span: Some(ens.span),
                                    evidence: BTreeSet::new(),
                                    status: t1,
                                });
                                return Some(obligations);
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
                            evidence: BTreeSet::new(),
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

    let st = ctx.last_proven.unwrap_or_else(|| {
        crate::prove_via_alethe(
            "(assume h1 (not (= 0 0)))\n(step t1 (= 0 0) :rule refl)\n(step t2 (cl) :rule resolution :premises (h1 t1))",
            &Signature::default(),
            &format!("(vc general_post {qname} tautology)"),
            spec_hash,
            policy,
            ProofTier::Tier0Builtin,
        )
    });
    obligations.push(ObligationResult {
        code: "V0104",
        kind: "postcondition_proven",
        message: format!(
            "All {} postcondition clause(s) ({} path VC(s)) for `{qname}` proved via exact Farkas certificates checked by trout-kernel.",
            ens_clauses.len(),
            ctx.proven_count
        ),
        span: impl_decl.sig.span,
        contract_span: Some(ens_clauses[0].span),
        evidence: if evidence.is_empty() {
            crate::tier0_evidence(&st)
        } else {
            evidence
        },
        status: st,
    });
    Some(obligations)
}

/// Symbolic call-precondition verifier for `ens`-free callers that branch on proved boolean
/// predicates (e.g., `if valid_count(n, cap) { require_valid(n, cap) }`).
pub(crate) fn verify_general_calls(
    qname: &str,
    spec_sig: &FnSig,
    impl_decl: &FnDecl,
    callees: &Callees<'_>,
    spec_hash: &str,
    policy: &VerifierPolicy,
) -> Option<Vec<ObligationResult>> {
    let sig_env = seed_sig_env(spec_sig)?;
    let mut req_dnf: Vec<Vec<LinIneq>> = vec![sig_env.type_guards.clone()];
    for c in &spec_sig.contracts {
        if c.kind == ContractKind::Req {
            let bf = lower_bool_form(
                &c.expr,
                &sig_env.init_env,
                &sig_env.init_env,
                None,
                callees,
                0,
            )?;
            req_dnf = dnf_and(&req_dnf, &bf.pos)?;
        }
    }

    let mut ctx = SymExecCtx {
        qname,
        spec_sig,
        impl_decl,
        sig_env: &sig_env,
        callees,
        spec_hash,
        policy,
        certify: true,
        serial: 0,
        proven_count: 0,
        last_proven: None,
        call_obligations: Vec::new(),
        hard_failure: None,
        rem_hints: Vec::new(),
    };

    for r_conj in &req_dnf {
        if sym_exec_block(
            &impl_decl.body,
            vec![SymState {
                guards: r_conj.clone(),
                env: sig_env.init_env.clone(),
                early_return: None,
            }],
            &mut ctx,
        )
        .is_none()
        {
            if let Some(fail_ob) = ctx.hard_failure.take() {
                let mut obligations = ctx.call_obligations;
                obligations.push(fail_ob);
                return Some(obligations);
            }
            return None;
        }
    }

    if ctx.call_obligations.is_empty() {
        None
    } else {
        Some(ctx.call_obligations)
    }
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
        if !crate::smt::cvc5_available() {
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
                    let (st, _) =
                        prove_tier1(vc, "sha256:general-ast-ci", &VerifierPolicy::default());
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

    #[test]
    fn verifies_and_refutes_128bit_integer_overflow() {
        let src = r#"
pub fn safe_u128_inc(x: u128) -> u128
  req x < u128::MAX
  ens ret == x + 1
{
    x + 1
}

pub fn unsafe_u128_inc(x: u128) -> u128
  ens ret == x + 1
{
    x + 1
}

pub fn safe_i128_neg(x: i128) -> i128
  req x > i128::MIN
  ens ret == -x
{
    -x
}

pub fn unsafe_i128_neg(x: i128) -> i128
  ens ret == -x
{
    -x
}
"#;
        let file = parse_source(src).unwrap();
        let reports = crate::verify_workspace(&[file], &[], &VerifierPolicy::default());
        let statuses = |name: &str| -> Vec<&ProofStatus> {
            reports
                .iter()
                .filter(|r| r.symbol == name)
                .flat_map(|r| r.obligations.iter().map(|o| &o.status))
                .collect()
        };
        assert!(!statuses("safe_u128_inc").is_empty());
        assert!(statuses("safe_u128_inc").iter().all(|s| s.is_proven()));
        assert!(
            statuses("unsafe_u128_inc")
                .iter()
                .any(|s| matches!(s, ProofStatus::Refuted { .. })),
            "expected refuted overflow for unsafe_u128_inc: {:?}",
            statuses("unsafe_u128_inc")
        );
        assert!(!statuses("safe_i128_neg").is_empty());
        assert!(statuses("safe_i128_neg").iter().all(|s| s.is_proven()));
        assert!(
            statuses("unsafe_i128_neg")
                .iter()
                .any(|s| matches!(s, ProofStatus::Refuted { .. })),
            "expected refuted overflow for unsafe_i128_neg: {:?}",
            statuses("unsafe_i128_neg")
        );
    }
}
