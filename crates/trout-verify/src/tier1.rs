//! Canonical Tier 1 verification conditions and the obligation-certificate check.
//!
//! A regenerated SMT-LIB VC is parsed into a [`CanonicalVc`] (comments dropped, solver
//! commands ignored), keyed by [`vc_key`], and an Alethe certificate counts for that VC only
//! when it passes `trout-kernel` and every top-level `assume` it makes structurally equals a
//! formula the VC asserts. Assumptions local to an `anchor` are discharged by its `subproof`
//! step, which the kernel scopes, so they are not obligation premises and are not compared.

use trout_check::{TARGET_ARITH_PROFILE, VerifierPolicy};
use trout_kernel::{
    CheckedCertificate, KERNEL_VERSION, KernelError, SExpr, Sha256, UnknownReason,
    check_alethe_proof, parse_sexprs,
};

/// A regenerated Tier 1 VC with comments and solver commands removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalVc {
    /// The whole `(set-logic L)` command, if present.
    pub logic: Option<SExpr>,
    /// Whole `declare-*` / `define-*` commands, in source order.
    pub decls: Vec<SExpr>,
    /// The body `f` of each `(assert f)`, in source order.
    pub asserts: Vec<SExpr>,
}

/// Parses an SMT-LIB VC into its canonical form.
///
/// Keeps `set-logic`, `declare-*` and `define-*` commands and `assert` bodies, ignores
/// `check-sat`, `get-proof`, `exit` and `set-option`, and rejects anything else, since an
/// unrecognized command could change what the asserts mean.
pub fn canonical_vc(smt_src: &str) -> Result<CanonicalVc, String> {
    let commands =
        parse_sexprs(smt_src).map_err(|e| format!("malformed SMT-LIB VC: {}", e.message))?;
    let mut vc = CanonicalVc {
        logic: None,
        decls: Vec::new(),
        asserts: Vec::new(),
    };
    for cmd in commands {
        let head = cmd
            .as_list()
            .and_then(|xs| xs.first())
            .and_then(SExpr::as_atom)
            .ok_or_else(|| format!("SMT-LIB VC has a non-command form `{}`", cmd.canonical()))?
            .to_string();
        match head.as_str() {
            "set-logic" => {
                if vc.logic.is_some() {
                    return Err("SMT-LIB VC sets the logic more than once".to_string());
                }
                vc.logic = Some(cmd);
            }
            "assert" => match cmd.as_list() {
                Some([_, body]) => vc.asserts.push(body.clone()),
                _ => {
                    return Err(format!(
                        "SMT-LIB VC has a malformed assert `{}`",
                        cmd.canonical()
                    ));
                }
            },
            "check-sat" | "get-proof" | "exit" | "set-option" => {}
            h if h.starts_with("declare-") || h.starts_with("define-") => vc.decls.push(cmd),
            other => {
                return Err(format!("SMT-LIB VC has an unsupported command `{other}`"));
            }
        }
    }
    Ok(vc)
}

/// Content key of a canonical VC under a verifier policy, as lowercase hex SHA-256.
///
/// The preimage is the domain tag, `KERNEL_VERSION`, `TARGET_ARITH_PROFILE`, the policy's
/// canonical string, the `set-logic` command (empty if absent), each declaration and each
/// `(assert f)`, all re-printed canonically and `\0`-separated.
pub fn vc_key(vc: &CanonicalVc, policy: &VerifierPolicy) -> String {
    let mut h = Sha256::new();
    let mut field = |s: &str| {
        h.update(s.as_bytes());
        h.update(b"\0");
    };
    field("trout-tier1-vc-v1");
    field(KERNEL_VERSION);
    field(TARGET_ARITH_PROFILE);
    field(&policy.canonical_str());
    field(&vc.logic.as_ref().map(SExpr::canonical).unwrap_or_default());
    for decl in &vc.decls {
        field(&decl.canonical());
    }
    for assert in &vc.asserts {
        field(&format!("(assert {})", assert.canonical()));
    }
    h.finalize_hex()
}

/// Checks `cert_text` with `trout-kernel` and requires every top-level `assume` it makes to
/// be a formula `vc` asserts (compared structurally after numeral normalization). The kernel
/// scopes `anchor` assumptions to their `subproof`, so those are not compared.
pub fn check_obligation_certificate(
    cert_text: &str,
    vc: &CanonicalVc,
) -> Result<CheckedCertificate, KernelError> {
    let checked = check_alethe_proof(cert_text)?;
    let asserted: Vec<SExpr> = vc.asserts.iter().map(normalize_numeral).collect();
    for assumption in &checked.assumptions {
        if !asserted.contains(&normalize_numeral(assumption)) {
            return Err(KernelError {
                reason: UnknownReason::CertificateInvalid,
                message: format!(
                    "certificate assumes a formula the obligation does not assert: `{}`",
                    assumption.canonical()
                ),
            });
        }
    }
    Ok(checked)
}

fn is_numeral(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// A rational constant `num/den` in lowest terms with `den > 0`.
#[derive(Clone, Copy)]
struct Rational {
    num: i128,
    den: i128,
}

impl Rational {
    fn new(num: i128, den: i128) -> Option<Self> {
        if den == 0 {
            return None;
        }
        let (mut a, mut b) = (num.checked_abs()?, den.checked_abs()?);
        while b != 0 {
            (a, b) = (b, a % b);
        }
        let g = a.max(1);
        let sign = if den < 0 { -1 } else { 1 };
        Some(Self {
            num: (num / g).checked_mul(sign)?,
            den: (den / g).checked_mul(sign)?,
        })
    }

    /// Reads `n`, `n.0` or `n/d`, each optionally prefixed with `-`.
    fn parse_atom(s: &str) -> Option<Self> {
        let (negative, magnitude) = match s.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, s),
        };
        let (num, den) = match magnitude.split_once('/') {
            Some((n, d)) => (n, d),
            None => (magnitude.strip_suffix(".0").unwrap_or(magnitude), "1"),
        };
        if !is_numeral(num) || !is_numeral(den) {
            return None;
        }
        let num: i128 = num.parse().ok()?;
        let r = Self::new(num, den.parse().ok()?)?;
        if negative { r.neg() } else { Some(r) }
    }

    fn of(e: &SExpr) -> Option<Self> {
        e.as_atom().and_then(Self::parse_atom)
    }

    fn neg(self) -> Option<Self> {
        Self::new(self.num.checked_neg()?, self.den)
    }

    fn div(self, other: Self) -> Option<Self> {
        Self::new(
            self.num.checked_mul(other.den)?,
            self.den.checked_mul(other.num)?,
        )
    }

    fn atom(self) -> SExpr {
        if self.den == 1 {
            SExpr::Atom(self.num.to_string())
        } else {
            SExpr::Atom(format!("{}/{}", self.num, self.den))
        }
    }
}

/// Rewrites every rational constant to one spelling, so meaning-preserving variants compare
/// equal: the atoms `n`, `n.0`, `n/d` (cvc5's rational form, including `n/1`) and their
/// `-`-prefixed forms, `(- c)` and `(/ c1 c2)` over constants all become the lowest-terms atom
/// `n`, `-n`, `n/d` or `-n/d`. Constants whose arithmetic would overflow are left as written.
fn normalize_numeral(e: &SExpr) -> SExpr {
    match e {
        SExpr::Atom(s) => Rational::parse_atom(s).map_or_else(|| e.clone(), Rational::atom),
        SExpr::List(xs) => {
            let xs: Vec<SExpr> = xs.iter().map(normalize_numeral).collect();
            let folded = match xs.as_slice() {
                [SExpr::Atom(op), c] if op == "-" => Rational::of(c).and_then(Rational::neg),
                [SExpr::Atom(op), c1, c2] if op == "/" => Rational::of(c1)
                    .zip(Rational::of(c2))
                    .and_then(|(a, b)| a.div(b)),
                _ => None,
            };
            folded.map_or_else(|| SExpr::List(xs), Rational::atom)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VC_X: &str = "\
; Trout General AST-to-SMT VC (pkg::alpha)
(set-logic QF_LRA)
(declare-const x Real)
(declare-const y Real)
(assert (<= x 10))
(assert (>= x 11))
(assert (>= y 0))
(check-sat)
(get-proof)
";

    fn vc(src: &str) -> CanonicalVc {
        canonical_vc(src).expect("VC parses")
    }

    fn assert_rejected(cert: &str, vc_src: &str, formula: &str) {
        check_alethe_proof(cert).expect("certificate must pass the kernel on its own");
        let err = check_obligation_certificate(cert, &vc(vc_src)).unwrap_err();
        assert_eq!(err.reason, UnknownReason::CertificateInvalid);
        assert_eq!(
            err.message,
            format!("certificate assumes a formula the obligation does not assert: `{formula}`")
        );
    }

    #[test]
    fn vc_key_ignores_comments_and_symbol_names_in_comments() {
        let other = VC_X.replace("pkg::alpha", "pkg::beta");
        assert_ne!(VC_X, other);
        let policy = VerifierPolicy::default();
        assert_eq!(vc_key(&vc(VC_X), &policy), vc_key(&vc(&other), &policy));
        let key = vc_key(&vc(VC_X), &policy);
        assert_eq!(key.len(), 64);
        assert!(key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    }

    #[test]
    fn vc_key_changes_with_policy() {
        let a = VerifierPolicy::default();
        let b = VerifierPolicy {
            rlimit: a.rlimit + 1,
            ..VerifierPolicy::default()
        };
        assert_ne!(vc_key(&vc(VC_X), &a), vc_key(&vc(VC_X), &b));
    }

    #[test]
    fn vc_key_changes_with_an_assert() {
        let policy = VerifierPolicy::default();
        let changed = VC_X.replace("(assert (>= y 0))", "(assert (>= y 1))");
        assert_ne!(vc_key(&vc(VC_X), &policy), vc_key(&vc(&changed), &policy));
    }

    #[test]
    fn accepts_certificate_whose_assumptions_are_asserted() {
        let cert = r#"
            (assume h1 (<= x 10))
            (assume h2 (>= x 11))
            (step t1 (cl) :rule la_generic :premises (h1 h2) :args (1 1))
        "#;
        let checked = check_obligation_certificate(cert, &vc(VC_X)).expect("asserted subset");
        assert_eq!(checked.assumption_count, 2);
    }

    #[test]
    fn rejects_unrelated_contradiction() {
        let vc_src = "\
(set-logic QF_LRA)
(declare-const x Real)
(assert (>= x 0))
(check-sat)
";
        let cert = r#"
            (assume h1 (<= y 10))
            (assume h2 (>= y 11))
            (step t1 (cl) :rule la_generic :premises (h1 h2) :args (1 1))
        "#;
        assert_rejected(cert, vc_src, "(<= y 10)");
    }

    #[test]
    fn rejects_one_extra_assumption() {
        let vc_src = "\
(set-logic QF_LRA)
(declare-const x Real)
(assert (<= x 10))
(check-sat)
";
        let cert = r#"
            (assume h1 (<= x 10))
            (assume h2 (>= x 11))
            (step t1 (cl) :rule la_generic :premises (h1 h2) :args (1 1))
        "#;
        assert_rejected(cert, vc_src, "(>= x 11)");
    }

    const VC_P: &str = "\
(set-logic QF_UF)
(declare-const p Bool)
(declare-const q Bool)
(assert p)
(assert (not p))
(check-sat)
";

    #[test]
    fn anchor_local_assumption_is_allowed() {
        let cert = r#"
            (assume a0 p)
            (assume a1 (not p))
            (anchor :step t2)
            (assume h_sub (and q (not q)))
            (step t1 (cl) :rule resolution :premises (a0 a1))
            (step t2 (cl (not (and q (not q)))) :rule subproof :discharge (h_sub))
            (step t3 (cl) :rule resolution :premises (a0 a1))
        "#;
        let checked = check_obligation_certificate(cert, &vc(VC_P))
            .expect("a discharged anchor assumption is not an obligation premise");
        assert_eq!(checked.assumptions, parse_sexprs("p (not p)").unwrap());
    }

    #[test]
    fn rejects_unasserted_top_level_assumption_even_with_anchors() {
        let cert = r#"
            (assume a0 p)
            (assume a1 (not p))
            (anchor :step t2)
            (assume h_sub q)
            (step t1 (cl) :rule resolution :premises (a0 a1))
            (step t2 (cl (not q)) :rule subproof :discharge (h_sub))
            (assume a2 q)
            (step t3 (cl) :rule resolution :premises (t2 a2))
        "#;
        assert_rejected(cert, VC_P, "q");
    }

    #[test]
    fn numerals_normalized() {
        let vc_src = "\
(set-logic QF_LRA)
(declare-const x Real)
(assert (>= x (- 1)))
(assert (<= x (- 2.0)))
(check-sat)
";
        let cert = r#"
            (assume h1 (>= x -1))
            (assume h2 (<= x -2))
            (step t1 (cl) :rule la_generic :premises (h1 h2) :args (1 1))
        "#;
        check_obligation_certificate(cert, &vc(vc_src)).expect("numeral spellings match");
    }

    #[test]
    fn cvc5_unit_denominator_rationals_normalized() {
        // cvc5 1.3.2 prints the VC's `(* (- 1) lo)` and `0` as `(* (- 1/1) lo)` and `0/1`.
        let vc_src = "\
(set-logic QF_LRA)
(declare-const hi Real)
(declare-const lo Real)
(assert (>= (+ hi (* (- 1) lo)) 0))
(assert (>= (+ lo (* (- 1) hi)) 1))
(check-sat)
";
        let cert = r#"
            (assume h1 (>= (+ hi (* (- 1/1) lo)) 0/1))
            (assume h2 (>= (+ lo (* (- 1/1) hi)) 1/1))
            (step t1 (cl) :rule la_generic :premises (h1 h2) :args (1 1))
        "#;
        check_obligation_certificate(cert, &vc(vc_src)).expect("`n/1` spellings match");
    }

    #[test]
    fn cvc5_negative_unit_denominator_atom_normalized() {
        // cvc5 1.3.2 evaluates `(- 1/1)` to the atom `-1/1` in anchor subproof assumptions.
        let vc_src = "\
(set-logic QF_LRA)
(declare-const a Real)
(declare-const b Real)
(assert (>= (+ a (* (- 1) b)) 0))
(assert (>= (+ b (* (- 1) a)) 1))
(check-sat)
";
        let cert = r#"
            (assume h1 (>= (+ a (* -1/1 b)) 0/1))
            (assume h2 (>= (+ b (* -1/1 a)) 1/1))
            (step t1 (cl) :rule la_generic :premises (h1 h2) :args (1 1))
        "#;
        check_obligation_certificate(cert, &vc(vc_src)).expect("`-n/1` spellings match");
    }

    #[test]
    fn cvc5_evaluated_rational_division_normalized() {
        // cvc5 1.3.2 evaluates the VC's `(/ (- 1) 1000000)` to the atom `-1/1000000` in anchor
        // subproof assumptions, and prints `(/ 1 1000000)` as `(/ 1/1 1000000/1)`.
        let vc_src = "\
(set-logic QF_LRA)
(declare-const n Real)
(declare-const acc Real)
(assert (>= (+ n (* (/ (- 1) 1000000) acc)) 0))
(assert (>= (+ n (* (/ 1 1000000) acc)) 0))
(check-sat)
";
        let canonical = vc(vc_src);
        let evaluated = parse_sexprs("(>= (+ n (* -1/1000000 acc)) 0/1)").unwrap();
        let printed = parse_sexprs("(>= (+ n (* (/ 1/1 1000000/1) acc)) 0/1)").unwrap();
        assert_eq!(
            normalize_numeral(&evaluated[0]),
            normalize_numeral(&canonical.asserts[0])
        );
        assert_eq!(
            normalize_numeral(&printed[0]),
            normalize_numeral(&canonical.asserts[1])
        );
        let reduced = parse_sexprs("(/ 2 4) 1/2 (/ 3 (- 6)) -1/2").unwrap();
        assert_eq!(
            normalize_numeral(&reduced[0]),
            normalize_numeral(&reduced[1])
        );
        assert_eq!(
            normalize_numeral(&reduced[2]),
            normalize_numeral(&reduced[3])
        );
        assert_ne!(
            normalize_numeral(&reduced[0]),
            normalize_numeral(&reduced[2])
        );
    }
}
