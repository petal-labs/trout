//! Canonical Tier 1 verification conditions and the obligation-certificate check.
//!
//! A regenerated SMT-LIB VC is parsed into a [`CanonicalVc`] (comments dropped, solver
//! commands ignored), keyed by [`vc_key`], and an Alethe certificate counts for that VC only
//! when it passes `trout-kernel` under the VC's declared signature, makes at least one
//! top-level `assume`, and every such `assume` structurally equals a formula the VC asserts.
//! Assumptions local to an `anchor` are discharged by its `subproof`
//! step, which the kernel scopes, so they are not obligation premises and are not compared.

use crate::smt::{cvc5_available, discover_cvc5, run_cvc5_alethe};
use std::cell::RefCell;
use std::collections::BTreeMap;
use trout_check::{TARGET_ARITH_PROFILE, VerifierPolicy};
use trout_kernel::{
    CheckedCertificate, FunSort, KERNEL_VERSION, KernelError, ProofCacheKeyInput, ProofStatus,
    ProofTier, SExpr, Sha256, Signature, Sort, UnknownReason, check_alethe_proof,
    compute_proof_cache_key, parse_sexprs,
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
/// unrecognized command could change what the asserts mean. Only `get-proof` and `exit` may
/// follow the first `check-sat`: an assert after it would belong to a second query, which
/// the canonical form would otherwise merge into the first.
pub fn canonical_vc(smt_src: &str) -> Result<CanonicalVc, String> {
    let commands =
        parse_sexprs(smt_src).map_err(|e| format!("malformed SMT-LIB VC: {}", e.message))?;
    let mut vc = CanonicalVc {
        logic: None,
        decls: Vec::new(),
        asserts: Vec::new(),
    };
    let mut checked_sat = false;
    for cmd in commands {
        let head = cmd
            .as_list()
            .and_then(|xs| xs.first())
            .and_then(SExpr::as_atom)
            .ok_or_else(|| format!("SMT-LIB VC has a non-command form `{}`", cmd.canonical()))?
            .to_string();
        if checked_sat && !matches!(head.as_str(), "get-proof" | "exit") {
            return Err(format!("SMT-LIB VC has `{head}` after `check-sat`"));
        }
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
            "check-sat" => checked_sat = true,
            "get-proof" | "exit" | "set-option" => {}
            h if h.starts_with("declare-") || h.starts_with("define-") => vc.decls.push(cmd),
            other => {
                return Err(format!("SMT-LIB VC has an unsupported command `{other}`"));
            }
        }
    }
    Ok(vc)
}

impl CanonicalVc {
    /// The sorts of the constants and functions the VC declares, for checking a certificate
    /// against it. Supports `declare-sort` (arity 0), `declare-const` and `declare-fun` over
    /// `Bool`, `Int`, `Real` and declared sorts; any other declaration is an error.
    pub fn signature(&self) -> Result<Signature, String> {
        let mut sorts: Vec<&str> = Vec::new();
        let mut sig = Signature::default();
        for decl in &self.decls {
            let parse_sort = |e: &SExpr| -> Result<Sort, String> {
                match e.as_atom() {
                    Some("Bool") => Ok(Sort::Bool),
                    Some("Int") => Ok(Sort::Int),
                    Some("Real") => Ok(Sort::Real),
                    Some(name) if sorts.contains(&name) => Ok(Sort::Uninterpreted(name.into())),
                    _ => Err(format!("unsupported sort `{}`", e.canonical())),
                }
            };
            let unsupported = || format!("unsupported declaration `{}`", decl.canonical());
            let items = decl.as_list().unwrap_or_default();
            let name = items
                .get(1)
                .and_then(SExpr::as_atom)
                .ok_or_else(unsupported)?;
            if sorts.contains(&name) || sig.consts.contains_key(name) || sig.funs.contains_key(name)
            {
                return Err(format!("`{name}` is declared more than once"));
            }
            match (items[0].as_atom(), &items[2..]) {
                (Some("declare-sort"), _) if matches!(name, "Bool" | "Int" | "Real") => {
                    return Err(format!(
                        "`declare-sort` redeclares the built-in sort `{name}`"
                    ));
                }
                (Some("declare-sort"), [arity]) if arity.as_atom() == Some("0") => {
                    sorts.push(name);
                }
                (Some("declare-const"), [sort]) => {
                    sig.consts.insert(name.into(), parse_sort(sort)?);
                }
                (Some("declare-fun"), [args, ret]) => {
                    let args = args.as_list().ok_or_else(unsupported)?;
                    let ret = parse_sort(ret)?;
                    if args.is_empty() {
                        sig.consts.insert(name.into(), ret);
                    } else {
                        let args = args.iter().map(parse_sort).collect::<Result<_, _>>()?;
                        sig.funs.insert(name.into(), FunSort { args, ret });
                    }
                }
                _ => return Err(unsupported()),
            }
        }
        Ok(sig)
    }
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

/// Checks `cert_text` with `trout-kernel` against the signature `vc` declares and requires it
/// to make at least one top-level `assume`, each a formula `vc` asserts (compared structurally
/// after numeral normalization). The kernel scopes `anchor` assumptions to their `subproof`,
/// so those are not compared.
pub fn check_obligation_certificate(
    cert_text: &str,
    vc: &CanonicalVc,
) -> Result<CheckedCertificate, KernelError> {
    let sig = vc.signature().map_err(|detail| KernelError {
        reason: UnknownReason::CertificateInvalid,
        message: format!("obligation signature: {detail}"),
    })?;
    let checked = check_alethe_proof(cert_text, &sig)?;
    check_assumptions_asserted(&checked, vc)?;
    Ok(checked)
}

/// Requires a kernel-checked certificate to use at least one top-level assumption, and each
/// of them to be a formula `vc` asserts. A refutation that uses no assertion would prove the
/// logic itself inconsistent, so it never counts for an obligation.
fn check_assumptions_asserted(
    checked: &CheckedCertificate,
    vc: &CanonicalVc,
) -> Result<(), KernelError> {
    if checked.assumptions.is_empty() {
        return Err(KernelError {
            reason: UnknownReason::CertificateInvalid,
            message: "certificate uses no assertion of the obligation".to_string(),
        });
    }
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
    Ok(())
}

/// Where a proven obligation's proof came from. Declaration order runs from least to most
/// external, so the most external source of a set is its `max`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProofEvidence {
    /// The built-in Tier 0 solver.
    Tier0,
    /// A local cvc5 run whose certificate passed the obligation-certificate check.
    LocalTier1,
    /// A certificate a package shipped in its proof bundle.
    Bundled,
}

/// Bundled Tier 1 certificates: package id → `vc_key` → certificate text. The root package's
/// id is `""` (a `SourceFile` without `package_id`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tier1Evidence {
    pub by_package: BTreeMap<String, BTreeMap<String, String>>,
}

thread_local! {
    static EVIDENCE: RefCell<Option<Tier1Evidence>> = const { RefCell::new(None) };
    /// The package id and symbol whose obligations are being verified, if any.
    static SCOPE: RefCell<Option<(String, String)>> = const { RefCell::new(None) };
    static REJECTIONS: RefCell<Vec<(String, String, String)>> = const { RefCell::new(Vec::new()) };
    static BUNDLED_HITS: RefCell<usize> = const { RefCell::new(0) };
}

/// Restores a thread-local to its previous value when the scope that replaced it ends.
struct Restore<T: 'static> {
    key: &'static std::thread::LocalKey<RefCell<T>>,
    prev: Option<T>,
}

impl<T: 'static> Restore<T> {
    fn replace(key: &'static std::thread::LocalKey<RefCell<T>>, value: T) -> Self {
        let prev = key.with(|cell| cell.replace(value));
        Self {
            key,
            prev: Some(prev),
        }
    }
}

impl<T: 'static> Drop for Restore<T> {
    fn drop(&mut self) {
        if let Some(prev) = self.prev.take() {
            self.key.with(|cell| *cell.borrow_mut() = prev);
        }
    }
}

/// Runs `f` with `ev` as the bundled Tier 1 evidence that [`prove_tier1`] may use.
pub fn with_tier1_evidence<R>(ev: Tier1Evidence, f: impl FnOnce() -> R) -> R {
    let _restore = Restore::replace(&EVIDENCE, Some(ev));
    f()
}

/// Runs `f` with `package` (`""` for the root) and `symbol` as the owner of the obligations
/// [`prove_tier1`] proves: only `package`'s evidence is used, and captured certificates are
/// attributed to both. Outside every such scope no bundled evidence is used.
pub fn with_tier1_scope<R>(package: &str, symbol: &str, f: impl FnOnce() -> R) -> R {
    let _restore = Restore::replace(&SCOPE, Some((package.to_string(), symbol.to_string())));
    f()
}

/// The current package id and symbol, as set by [`with_tier1_scope`].
pub(crate) fn current_scope() -> Option<(String, String)> {
    SCOPE.with(|cell| cell.borrow().clone())
}

/// Takes every bundled certificate [`prove_tier1`] rejected on this thread so far, as
/// `(package, vc_key, message)`.
pub fn take_tier1_rejections() -> Vec<(String, String, String)> {
    REJECTIONS.with(|cell| std::mem::take(&mut *cell.borrow_mut()))
}

/// Takes the number of VCs [`prove_tier1`] proved by bundled evidence on this thread so far.
pub(crate) fn take_bundled_hits() -> usize {
    BUNDLED_HITS.with(|cell| std::mem::take(&mut *cell.borrow_mut()))
}

/// The current package's bundled certificates, or `None` outside every [`with_tier1_scope`].
fn scoped_evidence<R>(f: impl FnOnce(&BTreeMap<String, String>) -> R) -> Option<R> {
    let (package, _) = current_scope()?;
    EVIDENCE.with(|cell| {
        cell.borrow()
            .as_ref()
            .and_then(|ev| ev.by_package.get(&package))
            .map(f)
    })
}

/// Whether a Tier 1 obligation can be attempted: cvc5 is available, or the current package
/// has bundled evidence.
pub fn tier1_available() -> bool {
    scoped_evidence(|certs| !certs.is_empty()).unwrap_or(false) || cvc5_available()
}

/// Proves a Tier 1 VC for the current package, and is the only way a Tier 1 proof is made.
///
/// 1. The VC is canonicalized and keyed by [`vc_key`].
/// 2. A bundled certificate of the current package (none outside [`with_tier1_scope`]) under
///    that key is checked with [`check_obligation_certificate`]. If it passes, the VC is
///    proven by `Bundled` evidence; if not, the rejection is recorded (see
///    [`take_tier1_rejections`]) and the next step runs.
/// 3. If cvc5 is available, its certificate gets the same check: proven by `LocalTier1`
///    evidence (and captured for export) or `Unknown`.
/// 4. Otherwise the VC is `Unknown` because cvc5 was not found.
pub fn prove_tier1(
    smt_src: &str,
    spec_hash: &str,
    policy: &VerifierPolicy,
) -> (ProofStatus, Option<ProofEvidence>) {
    let vc = match canonical_vc(smt_src) {
        Ok(vc) => vc,
        Err(detail) => {
            return (
                ProofStatus::Unknown {
                    reason: UnknownReason::CertificateInvalid,
                    detail,
                },
                None,
            );
        }
    };
    let key = vc_key(&vc, policy);
    let proven = |cert_hash: String| ProofStatus::Proven {
        cert_hash,
        tier: ProofTier::Tier1AletheKernel,
        cache_key: compute_proof_cache_key(&ProofCacheKeyInput {
            regenerated_vc_sexpr: smt_src,
            target_arith_profile: TARGET_ARITH_PROFILE,
            transitive_def_hashes: &[spec_hash.to_string()],
            verifier_policy: &policy.canonical_str(),
        }),
    };

    if let Some(cert) = scoped_evidence(|certs| certs.get(&key).cloned()).flatten() {
        match check_obligation_certificate(&cert, &vc) {
            Ok(checked) => {
                BUNDLED_HITS.with(|cell| *cell.borrow_mut() += 1);
                return (proven(checked.cert_hash), Some(ProofEvidence::Bundled));
            }
            Err(err) => {
                let (package, _) = current_scope().unwrap_or_default();
                REJECTIONS.with(|cell| cell.borrow_mut().push((package, key.clone(), err.message)));
            }
        }
    }

    let Some(cvc5) = discover_cvc5() else {
        return (
            ProofStatus::Unknown {
                reason: UnknownReason::UnsupportedTheory,
                detail: "Tier 1 SMT solver `cvc5` not found on PATH".to_string(),
            },
            None,
        );
    };
    let cert = match run_cvc5_alethe(&cvc5, smt_src, policy) {
        Ok(cert) => cert,
        Err(status) => return (status, None),
    };
    match check_obligation_certificate(&cert, &vc) {
        Ok(checked) => {
            crate::bundle::record_verified_cert(&key, &cert);
            (proven(checked.cert_hash), Some(ProofEvidence::LocalTier1))
        }
        Err(err) => (
            ProofStatus::Unknown {
                reason: err.reason,
                detail: err.message,
            },
            None,
        ),
    }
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
        let sig = vc(vc_src).signature().expect("VC signature");
        check_alethe_proof(cert, &sig).expect("certificate must pass the kernel on its own");
        let err = check_obligation_certificate(cert, &vc(vc_src)).unwrap_err();
        assert_eq!(err.reason, UnknownReason::CertificateInvalid);
        assert_eq!(
            err.message,
            format!("certificate assumes a formula the obligation does not assert: `{formula}`")
        );
    }

    #[test]
    fn only_get_proof_and_exit_may_follow_check_sat() {
        let base = "(declare-const x Int)\n(assert (<= x 0))\n(check-sat)\n";
        assert!(canonical_vc(&format!("{base}(get-proof)\n(exit)\n")).is_ok());
        assert!(canonical_vc(&format!("{base}(exit)\n")).is_ok());
        for (tail, head) in [
            ("(assert (>= x 1))", "assert"),
            ("(check-sat)", "check-sat"),
            ("(declare-const y Int)", "declare-const"),
            ("(set-option :produce-proofs true)", "set-option"),
            ("(get-proof)\n(assert (>= x 1))", "assert"),
        ] {
            assert_eq!(
                canonical_vc(&format!("{base}{tail}\n")).unwrap_err(),
                format!("SMT-LIB VC has `{head}` after `check-sat`"),
                "{tail}"
            );
        }
    }

    #[test]
    fn vc_may_not_declare_the_kernel_in_range_predicate() {
        // Declared, `in_range` is uninterpreted and `(not (in_range 0 1 0 5))` is
        // satisfiable, but `bounds_elim` reads it as the kernel's interval predicate.
        let vc_src = "(declare-fun in_range (Int Int Int Int) Bool)\n\
                      (assert (not (in_range 0 1 0 5)))\n(check-sat)\n";
        let cert = "(assume h1 (not (in_range 0 1 0 5)))\n\
                    (step t1 (cl) :rule bounds_elim :premises (h1) :args (0 1 0 5))";
        let err = check_obligation_certificate(cert, &vc(vc_src)).unwrap_err();
        assert_eq!(err.reason, UnknownReason::CertificateInvalid);
        assert_eq!(
            err.message,
            "signature declares `in_range`, which is a built-in"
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
        // `y` is declared, so the certificate is well-sorted and only its assumptions are wrong.
        let vc_src = "\
(set-logic QF_LRA)
(declare-const x Real)
(declare-const y Real)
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

    /// The kernel fixture: 21 steps, no assumptions, numerals used as Boolean literals.
    const FORGERY: &str =
        include_str!("../../trout-kernel/tests/fixtures/numeral_bool_forgery.alethe");

    #[test]
    fn zero_assumption_certificate_is_rejected() {
        // A sound kernel never refutes with no assumptions; if it ever did, the refutation
        // would show the logic inconsistent, not prove this obligation.
        let checked = CheckedCertificate {
            cert_hash: "sha256:0".into(),
            step_count: 21,
            assumption_count: 0,
            assumptions: Vec::new(),
        };
        let err = check_assumptions_asserted(&checked, &vc(VC_X)).unwrap_err();
        assert_eq!(err.reason, UnknownReason::CertificateInvalid);
        assert_eq!(
            err.message,
            "certificate uses no assertion of the obligation"
        );
    }

    #[test]
    fn forgery_rejected_by_obligation_check() {
        let vc_src = "(set-logic QF_LIA)(declare-const x Int)(assert (>= x 0))";
        let with_assume = format!("(assume h0 (>= x 0))\n{FORGERY}");
        for cert in [FORGERY, with_assume.as_str()] {
            let err = check_obligation_certificate(cert, &vc(vc_src)).unwrap_err();
            assert_eq!(err.reason, UnknownReason::CertificateInvalid);
            assert!(
                err.message.contains("ill-sorted term `(not 0)`"),
                "{}",
                err.message
            );
        }
    }

    #[test]
    fn signature_follows_the_declarations() {
        let vc_src = "\
(set-logic QF_UF)
(declare-sort UserId 0)
(declare-fun model_prof (UserId) Int)
(declare-fun flag () Bool)
(declare-const uid UserId)
(declare-const r Real)
";
        let sig = vc(vc_src).signature().unwrap();
        let user = Sort::Uninterpreted("UserId".into());
        assert_eq!(sig.consts.get("uid"), Some(&user));
        assert_eq!(sig.consts.get("flag"), Some(&Sort::Bool));
        assert_eq!(sig.consts.get("r"), Some(&Sort::Real));
        assert_eq!(
            sig.funs.get("model_prof"),
            Some(&FunSort {
                args: vec![user],
                ret: Sort::Int,
            })
        );
        assert_eq!(sig.consts.len() + sig.funs.len(), 4);
    }

    #[test]
    fn unsupported_declarations_have_no_signature() {
        for decls in [
            "(define-fun f () Int 1)",
            "(declare-sort S 1)",
            "(declare-const x S)",
            "(declare-const x (Array Int Int))",
            "(declare-const x Int)(declare-const x Int)",
            "(declare-sort S 0)(declare-const S S)",
            "(declare-sort Bool 0)",
            "(declare-sort Int 0)(declare-const x Int)",
            "(declare-sort Real 0)",
        ] {
            assert!(vc(decls).signature().is_err(), "{decls}");
            let cert = "(assume h1 (<= 0 0))\n(step t1 (cl) :rule resolution :premises (h1 h1))";
            let err = check_obligation_certificate(cert, &vc(decls)).unwrap_err();
            assert!(
                err.message.starts_with("obligation signature: "),
                "{}",
                err.message
            );
        }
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
