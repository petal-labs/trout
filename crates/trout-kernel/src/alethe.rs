//! Documented Hole-Free Alethe Certificate Checker (`trout-kernel`).
//!
//! Strictly rejects `hole`, `trust`, `oracle`, or any undocumented proof rule.
//! Every step must independently justify its conclusion from previously proven steps
//! or explicit assumptions, terminating in a refutation (`false`) of the negated VC.

use crate::sha256::sha256_prefixed;
use crate::verdict::UnknownReason;
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SExpr {
    Atom(String),
    List(Vec<SExpr>),
}

impl SExpr {
    pub fn as_atom(&self) -> Option<&str> {
        match self {
            Self::Atom(s) => Some(s.as_str()),
            Self::List(_) => None,
        }
    }

    pub fn as_list(&self) -> Option<&[SExpr]> {
        match self {
            Self::List(xs) => Some(xs.as_slice()),
            Self::Atom(_) => None,
        }
    }

    pub fn canonical(&self) -> String {
        match self {
            Self::Atom(s) => s.clone(),
            Self::List(xs) => {
                let parts: Vec<String> = xs.iter().map(Self::canonical).collect();
                format!("({})", parts.join(" "))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelError {
    pub reason: UnknownReason,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedCertificate {
    pub cert_hash: String,
    pub step_count: usize,
    pub assumption_count: usize,
}

/// Parses and deterministically verifies a hole-free Alethe proof certificate.
///
/// Documented accepted rules (v0.1 kernel subset):
/// - `assume`: introduces a hypothesis from the negated VC.
/// - `refl`: derives `(= x x)`.
/// - `symm`: from `(= a b)` derives `(= b a)`.
/// - `trans`: from `(= a b)` and `(= b c)` derives `(= a c)`.
/// - `not_not`: from `(not (not p))` derives `p`.
/// - `and_elim`: from `(and p1 ... pn)` derives any conjunct `pi`.
/// - `resolution`: from `p` and `(not p)` (or `(or a p)` and `(not p)`) derives `false` or residual clause.
/// - `la_generic`: verifies linear-arithmetic Farkas combination of linear inequalities yielding `0 <= c` with `c < 0` -> `false`.
/// - `bounds_elim`: verifies exact integer interval arithmetic containment `(in_bounds lo hi min_v max_v)` -> `false` when negated bound is contradicted.
/// - `pool_capacity`: verifies deterministic pool capacity obligation `(pool_ge rem needed)` against negated obligation -> `false`.
///
/// Any `hole`, `trust`, `oracle`, or unknown rule is immediately rejected with
/// `UnknownReason::CertificateHoleRejected` / `UnknownReason::CertificateInvalid`.
pub fn check_alethe_proof(cert_src: &str) -> Result<CheckedCertificate, KernelError> {
    let exprs = parse_sexprs(cert_src)?;
    if exprs.is_empty() {
        return Err(KernelError {
            reason: UnknownReason::CertificateInvalid,
            message: "empty proof certificate".to_string(),
        });
    }

    let mut env: BTreeMap<String, SExpr> = BTreeMap::new();
    let mut assumption_count = 0usize;
    let mut step_count = 0usize;
    let mut derived_false = false;

    for form in &exprs {
        let items = form.as_list().ok_or_else(|| KernelError {
            reason: UnknownReason::CertificateInvalid,
            message: "top-level certificate form must be an S-expression list".to_string(),
        })?;
        let head = items
            .first()
            .and_then(SExpr::as_atom)
            .ok_or_else(|| KernelError {
                reason: UnknownReason::CertificateInvalid,
                message: "certificate form missing head command".to_string(),
            })?;

        match head {
            "assume" => {
                if items.len() != 3 {
                    return Err(KernelError {
                        reason: UnknownReason::CertificateInvalid,
                        message: "`assume` requires `(assume <id> <formula>)`".to_string(),
                    });
                }
                let id = items[1]
                    .as_atom()
                    .ok_or_else(|| KernelError {
                        reason: UnknownReason::CertificateInvalid,
                        message: "`assume` id must be an atom".to_string(),
                    })?
                    .to_string();
                env.insert(id, items[2].clone());
                assumption_count += 1;
            }
            "step" => {
                if items.len() < 5 {
                    return Err(KernelError {
                        reason: UnknownReason::CertificateInvalid,
                        message: "`step` requires `(step <id> <clause> :rule <name> ...)`"
                            .to_string(),
                    });
                }
                let id = items[1]
                    .as_atom()
                    .ok_or_else(|| KernelError {
                        reason: UnknownReason::CertificateInvalid,
                        message: "`step` id must be an atom".to_string(),
                    })?
                    .to_string();
                let clause = &items[2];
                let mut rule: Option<&str> = None;
                let mut premise_ids: Vec<&str> = Vec::new();
                let mut args: Vec<SExpr> = Vec::new();

                let mut idx = 3;
                while idx < items.len() {
                    let kw = items[idx].as_atom().ok_or_else(|| KernelError {
                        reason: UnknownReason::CertificateInvalid,
                        message: "expected keyword (`:rule`, `:premises`, `:args`)".to_string(),
                    })?;
                    if idx + 1 >= items.len() {
                        return Err(KernelError {
                            reason: UnknownReason::CertificateInvalid,
                            message: format!("missing value after `{kw}`"),
                        });
                    }
                    match kw {
                        ":rule" => {
                            rule = items[idx + 1].as_atom();
                        }
                        ":premises" => {
                            let plist = items[idx + 1].as_list().ok_or_else(|| KernelError {
                                reason: UnknownReason::CertificateInvalid,
                                message: "`:premises` must be a list of step IDs".to_string(),
                            })?;
                            for p in plist {
                                let pid = p.as_atom().ok_or_else(|| KernelError {
                                    reason: UnknownReason::CertificateInvalid,
                                    message: "premise ID must be an atom".to_string(),
                                })?;
                                premise_ids.push(pid);
                            }
                        }
                        ":args" => {
                            let alist = items[idx + 1].as_list().ok_or_else(|| KernelError {
                                reason: UnknownReason::CertificateInvalid,
                                message: "`:args` must be a list".to_string(),
                            })?;
                            args = alist.to_vec();
                        }
                        other => {
                            return Err(KernelError {
                                reason: UnknownReason::CertificateInvalid,
                                message: format!("unsupported step attribute `{other}`"),
                            });
                        }
                    }
                    idx += 2;
                }

                let rule_name = rule.ok_or_else(|| KernelError {
                    reason: UnknownReason::CertificateInvalid,
                    message: format!("step `{id}` missing `:rule`"),
                })?;

                // Hard rejection of holes, trust steps, and external oracles.
                if matches!(rule_name, "hole" | "trust" | "oracle" | "sorry" | "admit") {
                    return Err(KernelError {
                        reason: UnknownReason::CertificateHoleRejected,
                        message: format!(
                            "step `{id}` uses forbidden unverified rule `{rule_name}`"
                        ),
                    });
                }

                let mut premises = Vec::with_capacity(premise_ids.len());
                for pid in &premise_ids {
                    let p = env.get(*pid).ok_or_else(|| KernelError {
                        reason: UnknownReason::CertificateInvalid,
                        message: format!("step `{id}` references unknown premise `{pid}`"),
                    })?;
                    premises.push(p);
                }

                verify_rule(rule_name, clause, &premises, &args)?;
                if is_false_clause(clause) {
                    derived_false = true;
                }
                env.insert(id, clause.clone());
                step_count += 1;
            }
            other => {
                return Err(KernelError {
                    reason: UnknownReason::CertificateInvalid,
                    message: format!("unsupported Alethe command `{other}`"),
                });
            }
        }
    }

    if !derived_false {
        return Err(KernelError {
            reason: UnknownReason::CertificateInvalid,
            message: "certificate did not derive empty clause `(cl)` / `false`".to_string(),
        });
    }

    let canonical_all: String = exprs
        .iter()
        .map(SExpr::canonical)
        .collect::<Vec<_>>()
        .join("\n");
    Ok(CheckedCertificate {
        cert_hash: sha256_prefixed(canonical_all.as_bytes()),
        step_count,
        assumption_count,
    })
}

fn is_false_clause(clause: &SExpr) -> bool {
    match clause {
        SExpr::Atom(s) => s == "false",
        SExpr::List(xs) => {
            xs.is_empty()
                || (xs.len() == 1 && xs[0].as_atom() == Some("cl"))
                || (xs.len() == 2
                    && xs[0].as_atom() == Some("cl")
                    && xs[1].as_atom() == Some("false"))
        }
    }
}

fn unwrap_cl(expr: &SExpr) -> &SExpr {
    if let SExpr::List(xs) = expr
        && xs.len() == 2
        && xs[0].as_atom() == Some("cl")
    {
        return &xs[1];
    }
    expr
}

fn verify_rule(
    rule: &str,
    clause: &SExpr,
    premises: &[&SExpr],
    args: &[SExpr],
) -> Result<(), KernelError> {
    let target = unwrap_cl(clause);
    match rule {
        "refl" => {
            if let SExpr::List(xs) = target
                && xs.len() == 3
                && xs[0].as_atom() == Some("=")
                && xs[1] == xs[2]
            {
                return Ok(());
            }
            Err(invalid("`refl` requires `(= x x)`"))
        }
        "symm" => {
            if premises.len() != 1 {
                return Err(invalid("`symm` requires exactly 1 premise"));
            }
            if let (SExpr::List(p), SExpr::List(t)) = (unwrap_cl(premises[0]), target)
                && p.len() == 3
                && t.len() == 3
                && p[0].as_atom() == Some("=")
                && t[0].as_atom() == Some("=")
                && p[1] == t[2]
                && p[2] == t[1]
            {
                return Ok(());
            }
            Err(invalid(
                "`symm` conclusion does not match reversed equality",
            ))
        }
        "trans" => {
            if premises.len() != 2 {
                return Err(invalid("`trans` requires exactly 2 premises"));
            }
            if let (SExpr::List(p1), SExpr::List(p2), SExpr::List(t)) =
                (unwrap_cl(premises[0]), unwrap_cl(premises[1]), target)
                && p1.len() == 3
                && p2.len() == 3
                && t.len() == 3
                && p1[0].as_atom() == Some("=")
                && p2[0].as_atom() == Some("=")
                && t[0].as_atom() == Some("=")
                && p1[2] == p2[1]
                && t[1] == p1[1]
                && t[2] == p2[2]
            {
                return Ok(());
            }
            Err(invalid("`trans` equality chain mismatch"))
        }
        "not_not" => {
            if premises.len() != 1 {
                return Err(invalid("`not_not` requires 1 premise"));
            }
            if let SExpr::List(outer) = unwrap_cl(premises[0])
                && outer.len() == 2
                && outer[0].as_atom() == Some("not")
                && let SExpr::List(inner) = &outer[1]
                && inner.len() == 2
                && inner[0].as_atom() == Some("not")
                && &inner[1] == target
            {
                return Ok(());
            }
            Err(invalid("`not_not` premise must be `(not (not target))`"))
        }
        "and_elim" => {
            if premises.len() != 1 {
                return Err(invalid("`and_elim` requires 1 premise"));
            }
            if let SExpr::List(xs) = unwrap_cl(premises[0])
                && xs.first().and_then(SExpr::as_atom) == Some("and")
                && xs[1..].iter().any(|c| c == target)
            {
                return Ok(());
            }
            Err(invalid(
                "`and_elim` target not found in conjunction premise",
            ))
        }
        "resolution" => {
            if premises.len() != 2 {
                return Err(invalid("`resolution` requires 2 premises"));
            }
            let p0 = unwrap_cl(premises[0]);
            let p1 = unwrap_cl(premises[1]);
            if is_false_clause(clause) && (is_negation_of(p0, p1) || is_negation_of(p1, p0)) {
                return Ok(());
            }
            Err(invalid("`resolution` premises are not complementary"))
        }
        "la_generic" => verify_la_generic(clause, premises, args),
        "bounds_elim" => verify_bounds_elim(clause, premises, args),
        "pool_capacity" => verify_pool_capacity(clause, premises),
        other => Err(KernelError {
            reason: UnknownReason::CertificateInvalid,
            message: format!("undocumented Alethe rule `{other}` rejected by trout-kernel"),
        }),
    }
}

fn is_negation_of(neg: &SExpr, pos: &SExpr) -> bool {
    if let SExpr::List(xs) = neg
        && xs.len() == 2
        && xs[0].as_atom() == Some("not")
    {
        return &xs[1] == pos;
    }
    false
}

/// Verifies a Farkas linear-arithmetic contradiction over integer inequalities:
/// Premises are `<=` / `<` / `>=` / `>` over linear combinations of variables and constants,
/// and `:args` carries strictly positive integer weights `[w1, w2, ...]` such that
/// sum(wi * lhs_i) == sum(wi * rhs_i) in all variables and constant sum yields `0 <= c` with `c < 0`.
fn verify_la_generic(
    clause: &SExpr,
    premises: &[&SExpr],
    args: &[SExpr],
) -> Result<(), KernelError> {
    if !is_false_clause(clause) {
        return Err(invalid("`la_generic` must derive `false` / `(cl)`"));
    }
    if premises.is_empty() || premises.len() != args.len() {
        return Err(invalid(
            "`la_generic` requires one positive Farkas weight per premise",
        ));
    }

    let mut coeffs: BTreeMap<String, i128> = BTreeMap::new();
    let mut const_rhs: i128 = 0;

    for (prem, weight_sexpr) in premises.iter().zip(args.iter()) {
        let w = parse_i128(weight_sexpr)?;
        if w <= 0 {
            return Err(invalid(
                "`la_generic` Farkas weights must be strictly positive",
            ));
        }
        let (p_coeffs, p_rhs) = parse_linear_ineq(unwrap_cl(prem))?;
        for (var, c) in p_coeffs {
            let term = c
                .checked_mul(w)
                .ok_or_else(|| invalid("Farkas weight overflow"))?;
            let entry = coeffs.entry(var).or_insert(0);
            *entry = entry
                .checked_add(term)
                .ok_or_else(|| invalid("Farkas coeff overflow"))?;
        }
        let rhs_term = p_rhs
            .checked_mul(w)
            .ok_or_else(|| invalid("Farkas rhs overflow"))?;
        const_rhs = const_rhs
            .checked_add(rhs_term)
            .ok_or_else(|| invalid("Farkas constant overflow"))?;
    }

    for (var, c) in &coeffs {
        if *c != 0 {
            return Err(invalid(&format!(
                "`la_generic` variable `{var}` did not cancel (residual coefficient {c})"
            )));
        }
    }

    // Resulting normalized inequality is `0 <= const_rhs`. Contradiction holds iff `const_rhs < 0`.
    if const_rhs < 0 {
        Ok(())
    } else {
        Err(invalid(&format!(
            "`la_generic` combination `0 <= {const_rhs}` is not a contradiction"
        )))
    }
}

/// Parses an integer inequality into normalized form `sum(c_i * x_i) <= rhs`.
fn parse_linear_ineq(expr: &SExpr) -> Result<(BTreeMap<String, i128>, i128), KernelError> {
    let SExpr::List(xs) = expr else {
        return Err(invalid("linear inequality must be a list"));
    };
    if xs.len() != 3 {
        return Err(invalid("linear inequality must be `(op lhs rhs)`"));
    }
    let op = xs[0]
        .as_atom()
        .ok_or_else(|| invalid("missing inequality operator"))?;
    let (lhs_c, lhs_k) = parse_linear_term(&xs[1])?;
    let (rhs_c, rhs_k) = parse_linear_term(&xs[2])?;

    // Compute diff = lhs - rhs (vars on left, constant moved to right: vars <= rhs_k - lhs_k)
    let mut vars = lhs_c;
    for (v, c) in rhs_c {
        let entry = vars.entry(v).or_insert(0);
        *entry = entry
            .checked_sub(c)
            .ok_or_else(|| invalid("linear term overflow"))?;
    }
    let rhs = rhs_k
        .checked_sub(lhs_k)
        .ok_or_else(|| invalid("linear constant overflow"))?;

    match op {
        "<=" => Ok((vars, rhs)),
        "<" => Ok((
            vars,
            rhs.checked_sub(1).ok_or_else(|| invalid("underflow"))?,
        )),
        ">=" => {
            let neg_vars = negate_map(vars)?;
            Ok((
                neg_vars,
                rhs.checked_neg().ok_or_else(|| invalid("overflow"))?,
            ))
        }
        ">" => {
            let neg_vars = negate_map(vars)?;
            let neg_rhs = rhs
                .checked_neg()
                .and_then(|v| v.checked_sub(1))
                .ok_or_else(|| invalid("overflow"))?;
            Ok((neg_vars, neg_rhs))
        }
        _ => Err(invalid(&format!("unsupported linear operator `{op}`"))),
    }
}

fn negate_map(map: BTreeMap<String, i128>) -> Result<BTreeMap<String, i128>, KernelError> {
    let mut out = BTreeMap::new();
    for (k, v) in map {
        out.insert(k, v.checked_neg().ok_or_else(|| invalid("neg overflow"))?);
    }
    Ok(out)
}

fn parse_linear_term(expr: &SExpr) -> Result<(BTreeMap<String, i128>, i128), KernelError> {
    match expr {
        SExpr::Atom(s) => {
            if let Ok(n) = s.parse::<i128>() {
                Ok((BTreeMap::new(), n))
            } else {
                let mut m = BTreeMap::new();
                m.insert(s.clone(), 1);
                Ok((m, 0))
            }
        }
        SExpr::List(xs) if !xs.is_empty() => {
            let op = xs[0]
                .as_atom()
                .ok_or_else(|| invalid("expected operator"))?;
            match op {
                "-" if xs.len() == 2 => {
                    let (m, k) = parse_linear_term(&xs[1])?;
                    Ok((
                        negate_map(m)?,
                        k.checked_neg().ok_or_else(|| invalid("overflow"))?,
                    ))
                }
                "+" => {
                    let mut acc_m: BTreeMap<String, i128> = BTreeMap::new();
                    let mut acc_k: i128 = 0;
                    for sub in &xs[1..] {
                        let (m, k) = parse_linear_term(sub)?;
                        for (v, c) in m {
                            let e = acc_m.entry(v).or_insert(0);
                            *e = e.checked_add(c).ok_or_else(|| invalid("overflow"))?;
                        }
                        acc_k = acc_k.checked_add(k).ok_or_else(|| invalid("overflow"))?;
                    }
                    Ok((acc_m, acc_k))
                }
                "-" if xs.len() == 3 => {
                    let (mut m1, k1) = parse_linear_term(&xs[1])?;
                    let (m2, k2) = parse_linear_term(&xs[2])?;
                    for (v, c) in m2 {
                        let e = m1.entry(v).or_insert(0);
                        *e = e.checked_sub(c).ok_or_else(|| invalid("overflow"))?;
                    }
                    Ok((m1, k1.checked_sub(k2).ok_or_else(|| invalid("overflow"))?))
                }
                "*" if xs.len() == 3 => {
                    let (m1, k1) = parse_linear_term(&xs[1])?;
                    let (m2, k2) = parse_linear_term(&xs[2])?;
                    if m1.is_empty() {
                        let mut out = BTreeMap::new();
                        for (v, c) in m2 {
                            out.insert(v, c.checked_mul(k1).ok_or_else(|| invalid("overflow"))?);
                        }
                        Ok((out, k1.checked_mul(k2).ok_or_else(|| invalid("overflow"))?))
                    } else if m2.is_empty() {
                        let mut out = BTreeMap::new();
                        for (v, c) in m1 {
                            out.insert(v, c.checked_mul(k2).ok_or_else(|| invalid("overflow"))?);
                        }
                        Ok((out, k1.checked_mul(k2).ok_or_else(|| invalid("overflow"))?))
                    } else {
                        Err(invalid("nonlinear product in `la_generic`"))
                    }
                }
                _ => Err(invalid(&format!("unsupported term operator `{op}`"))),
            }
        }
        _ => Err(invalid("empty term list")),
    }
}

/// Verifies exact integer interval containment:
/// args = `[lo, hi, target_min, target_max]` proving `target_min <= lo <= hi <= target_max`,
/// contradicting an assumption `(not (in_range lo hi target_min target_max))`.
fn verify_bounds_elim(
    clause: &SExpr,
    premises: &[&SExpr],
    args: &[SExpr],
) -> Result<(), KernelError> {
    if !is_false_clause(clause) || args.len() != 4 || premises.len() != 1 {
        return Err(invalid(
            "`bounds_elim` requires 1 negated-range premise and 4 integer args `[lo hi min max]`",
        ));
    }
    let lo = parse_i128(&args[0])?;
    let hi = parse_i128(&args[1])?;
    let min_v = parse_i128(&args[2])?;
    let max_v = parse_i128(&args[3])?;
    if lo > hi || lo < min_v || hi > max_v {
        return Err(invalid(&format!(
            "`bounds_elim` interval [{lo}, {hi}] is NOT contained in [{min_v}, {max_v}]"
        )));
    }
    let expected = SExpr::List(vec![
        SExpr::Atom("not".into()),
        SExpr::List(vec![
            SExpr::Atom("in_range".into()),
            args[0].clone(),
            args[1].clone(),
            args[2].clone(),
            args[3].clone(),
        ]),
    ]);
    if unwrap_cl(premises[0]) == &expected {
        Ok(())
    } else {
        Err(invalid(
            "`bounds_elim` premise does not match negated range obligation",
        ))
    }
}

/// Verifies pool capacity discharge:
/// Premise 0: `(pool_rem_ge rem needed)` (established precondition)
/// Premise 1: `(not (pool_rem_ge rem needed))` (negated allocation obligation)
fn verify_pool_capacity(clause: &SExpr, premises: &[&SExpr]) -> Result<(), KernelError> {
    if !is_false_clause(clause) || premises.len() != 2 {
        return Err(invalid(
            "`pool_capacity` requires 2 complementary capacity premises",
        ));
    }
    let p0 = unwrap_cl(premises[0]);
    let p1 = unwrap_cl(premises[1]);
    if is_negation_of(p1, p0) || is_negation_of(p0, p1) {
        Ok(())
    } else {
        Err(invalid(
            "`pool_capacity` premises do not complement each other",
        ))
    }
}

fn parse_i128(sexpr: &SExpr) -> Result<i128, KernelError> {
    match sexpr {
        SExpr::Atom(s) => s
            .parse::<i128>()
            .map_err(|_| invalid(&format!("expected integer atom, found `{s}`"))),
        SExpr::List(xs) if xs.len() == 2 && xs[0].as_atom() == Some("-") => {
            let n = parse_i128(&xs[1])?;
            n.checked_neg()
                .ok_or_else(|| invalid("integer negation overflow"))
        }
        _ => Err(invalid("expected integer S-expression")),
    }
}

fn invalid(msg: &str) -> KernelError {
    KernelError {
        reason: UnknownReason::CertificateInvalid,
        message: msg.to_string(),
    }
}

pub fn parse_sexprs(src: &str) -> Result<Vec<SExpr>, KernelError> {
    let mut tokens = Vec::new();
    let bytes = src.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b';' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'(' {
            tokens.push("(".to_string());
            i += 1;
        } else if b == b')' {
            tokens.push(")".to_string());
            i += 1;
        } else {
            let start = i;
            while i < bytes.len()
                && !bytes[i].is_ascii_whitespace()
                && bytes[i] != b'('
                && bytes[i] != b')'
                && bytes[i] != b';'
            {
                i += 1;
            }
            tokens.push(src[start..i].to_string());
        }
    }

    let mut pos = 0;
    let mut out = Vec::new();
    while pos < tokens.len() {
        out.push(parse_one(&tokens, &mut pos)?);
    }
    Ok(out)
}

fn parse_one(tokens: &[String], pos: &mut usize) -> Result<SExpr, KernelError> {
    let tok = tokens
        .get(*pos)
        .ok_or_else(|| invalid("unexpected end of S-expression"))?;
    if tok == "(" {
        *pos += 1;
        let mut items = Vec::new();
        while let Some(next) = tokens.get(*pos) {
            if next == ")" {
                *pos += 1;
                return Ok(SExpr::List(items));
            }
            items.push(parse_one(tokens, pos)?);
        }
        Err(invalid("unclosed `(` in S-expression"))
    } else if tok == ")" {
        Err(invalid("unexpected `)` in S-expression"))
    } else {
        *pos += 1;
        Ok(SExpr::Atom(tok.clone()))
    }
}
