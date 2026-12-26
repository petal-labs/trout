//! Documented Hole-Free Alethe Certificate Checker (`trout-kernel`).
//!
//! Zero external dependencies, zero `unsafe`, `< 5k LOC` Trusted Computing Base.
//! Strictly rejects `hole`, `trust`, `trust_f`, `oracle`, `sorry`, `admit`, or any
//! undocumented proof rule. Every accepted step independently verifies its mathematical
//! side-conditions from previously proven steps or explicit assumptions, terminating in
//! a refutation (`(cl)` / `false`) of the negated verification condition.

use crate::sha256::sha256_prefixed;
use crate::sorts::{
    Signature, Sort, check_arg_sorts, check_clause_sorts, check_signature, literal_sort,
    require_numeric,
};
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
    /// Every `assume` formula, in certificate order.
    pub assumptions: Vec<SExpr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct U256 {
    hi: u128,
    lo: u128,
}

impl U256 {
    const ZERO: Self = Self { hi: 0, lo: 0 };
    const ONE: Self = Self { hi: 0, lo: 1 };

    const fn from_u128(lo: u128) -> Self {
        Self { hi: 0, lo }
    }

    const fn is_zero(self) -> bool {
        self.hi == 0 && self.lo == 0
    }

    fn leading_zeros(self) -> u32 {
        if self.hi != 0 {
            self.hi.leading_zeros()
        } else {
            128 + self.lo.leading_zeros()
        }
    }

    fn bit(self, idx: u32) -> bool {
        if idx >= 128 {
            ((self.hi >> (idx - 128)) & 1) != 0
        } else {
            ((self.lo >> idx) & 1) != 0
        }
    }

    fn set_bit(&mut self, idx: u32) {
        if idx >= 128 {
            self.hi |= 1u128 << (idx - 128);
        } else {
            self.lo |= 1u128 << idx;
        }
    }

    fn shl1(self) -> (Self, bool) {
        let carry_out = (self.hi >> 127) != 0;
        let carry_mid = self.lo >> 127;
        (
            Self {
                hi: (self.hi << 1) | carry_mid,
                lo: self.lo << 1,
            },
            carry_out,
        )
    }

    fn checked_add(self, rhs: Self) -> Option<Self> {
        let (lo, carry) = self.lo.overflowing_add(rhs.lo);
        let hi = self
            .hi
            .checked_add(rhs.hi)?
            .checked_add(u128::from(carry))?;
        Some(Self { hi, lo })
    }

    fn wrapping_sub(self, rhs: Self) -> Self {
        let (lo, borrow) = self.lo.overflowing_sub(rhs.lo);
        let hi = self
            .hi
            .wrapping_sub(rhs.hi)
            .wrapping_sub(u128::from(borrow));
        Self { hi, lo }
    }

    fn mul_u128_wide(a: u128, b: u128) -> Self {
        let mask = u128::from(u64::MAX);
        let (al, ah) = (a & mask, a >> 64);
        let (bl, bh) = (b & mask, b >> 64);
        let (p0, p1, p2, p3) = (al * bl, al * bh, ah * bl, ah * bh);
        let mid = (p0 >> 64) + (p1 & mask) + (p2 & mask);
        let lo = (p0 & mask) | (mid << 64);
        let hi = p3 + (p1 >> 64) + (p2 >> 64) + (mid >> 64);
        Self { hi, lo }
    }

    fn checked_mul(self, rhs: Self) -> Option<Self> {
        if self.hi != 0 && rhs.hi != 0 {
            return None;
        }
        let low = Self::mul_u128_wide(self.lo, rhs.lo);
        let c1 = self.hi.checked_mul(rhs.lo)?;
        let c2 = self.lo.checked_mul(rhs.hi)?;
        let hi = low.hi.checked_add(c1)?.checked_add(c2)?;
        Some(Self { hi, lo: low.lo })
    }

    fn div_rem(self, rhs: Self) -> (Self, Self) {
        if self.hi == 0 && rhs.hi == 0 {
            return (
                Self::from_u128(self.lo / rhs.lo),
                Self::from_u128(self.lo % rhs.lo),
            );
        }
        if self < rhs {
            return (Self::ZERO, self);
        }
        let mut q = Self::ZERO;
        let mut r = Self::ZERO;
        let bits = 256 - self.leading_zeros();
        for i in (0..bits).rev() {
            let (mut next_r, carry) = r.shl1();
            if self.bit(i) {
                next_r.lo |= 1;
            }
            if carry || next_r >= rhs {
                r = next_r.wrapping_sub(rhs);
                q.set_bit(i);
            } else {
                r = next_r;
            }
        }
        (q, r)
    }

    fn gcd(mut a: Self, mut b: Self) -> Self {
        while !b.is_zero() {
            let (_, r) = a.div_rem(b);
            a = b;
            b = r;
        }
        if a.is_zero() { Self::ONE } else { a }
    }

    fn parse_radix(s: &str, radix: u32) -> Option<Self> {
        if s.is_empty() {
            return None;
        }
        let base = Self::from_u128(u128::from(radix));
        let mut acc = Self::ZERO;
        for ch in s.chars() {
            let d = ch.to_digit(radix)?;
            acc = acc
                .checked_mul(base)?
                .checked_add(Self::from_u128(u128::from(d)))?;
        }
        Some(acc)
    }
}

impl std::fmt::Display for U256 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.hi == 0 {
            return write!(f, "{}", self.lo);
        }
        let ten = Self::from_u128(10);
        let mut cur = *self;
        let mut buf = [0u8; 80];
        let mut pos = buf.len();
        while !cur.is_zero() {
            let (q, r) = cur.div_rem(ten);
            pos -= 1;
            buf[pos] = b'0' + (r.lo as u8);
            cur = q;
        }
        let s = std::str::from_utf8(&buf[pos..]).unwrap_or("0");
        f.write_str(s)
    }
}

/// Exact signed 256-bit magnitude integer (`[-2^256 + 1, 2^256 - 1]`), zero dependencies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct I256 {
    neg: bool,
    mag: U256,
}

impl I256 {
    pub const ZERO: Self = Self {
        neg: false,
        mag: U256::ZERO,
    };
    pub const ONE: Self = Self {
        neg: false,
        mag: U256::ONE,
    };

    const fn from_parts(neg: bool, mag: U256) -> Self {
        Self {
            neg: neg && !mag.is_zero(),
            mag,
        }
    }

    pub const fn from_i128(n: i128) -> Self {
        Self::from_parts(n < 0, U256::from_u128(n.unsigned_abs()))
    }

    pub const fn from_u128(n: u128) -> Self {
        Self::from_parts(false, U256::from_u128(n))
    }

    pub const fn is_zero(self) -> bool {
        self.mag.is_zero()
    }

    pub const fn is_neg(self) -> bool {
        self.neg
    }

    pub const fn is_pos(self) -> bool {
        !self.neg && !self.mag.is_zero()
    }

    pub const fn neg(self) -> Self {
        Self::from_parts(!self.neg, self.mag)
    }

    pub const fn abs(self) -> Self {
        Self::from_parts(false, self.mag)
    }

    pub fn abs_string(self) -> String {
        self.mag.to_string()
    }

    pub fn checked_add(self, rhs: Self) -> Option<Self> {
        if self.neg == rhs.neg {
            Some(Self::from_parts(self.neg, self.mag.checked_add(rhs.mag)?))
        } else if self.mag >= rhs.mag {
            Some(Self::from_parts(self.neg, self.mag.wrapping_sub(rhs.mag)))
        } else {
            Some(Self::from_parts(rhs.neg, rhs.mag.wrapping_sub(self.mag)))
        }
    }

    pub fn checked_sub(self, rhs: Self) -> Option<Self> {
        self.checked_add(rhs.neg())
    }

    pub fn checked_mul(self, rhs: Self) -> Option<Self> {
        Some(Self::from_parts(
            self.neg ^ rhs.neg,
            self.mag.checked_mul(rhs.mag)?,
        ))
    }

    pub fn div_rem(self, rhs: Self) -> Option<(Self, Self)> {
        if rhs.is_zero() {
            return None;
        }
        let (q, r) = self.mag.div_rem(rhs.mag);
        Some((
            Self::from_parts(self.neg ^ rhs.neg, q),
            Self::from_parts(self.neg, r),
        ))
    }

    pub fn checked_div(self, rhs: Self) -> Option<Self> {
        self.div_rem(rhs).map(|(q, _)| q)
    }

    pub fn checked_rem(self, rhs: Self) -> Option<Self> {
        self.div_rem(rhs).map(|(_, r)| r)
    }

    pub fn gcd(self, rhs: Self) -> Self {
        Self::from_parts(false, U256::gcd(self.mag, rhs.mag))
    }

    pub fn pow10(exp: u32) -> Option<Self> {
        let ten = U256::from_u128(10);
        let mut acc = U256::ONE;
        for _ in 0..exp {
            acc = acc.checked_mul(ten)?;
        }
        Some(Self::from_parts(false, acc))
    }

    pub fn parse_dec(s: &str) -> Option<Self> {
        let (neg, digits) = match s.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, s),
        };
        Some(Self::from_parts(neg, U256::parse_radix(digits, 10)?))
    }

    pub fn parse_trout_int(raw: &str) -> Option<Self> {
        let cleaned = raw.replace('_', "");
        let (neg, body) = match cleaned.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, cleaned.as_str()),
        };
        let mag = if let Some(h) = body.strip_prefix("0x").or_else(|| body.strip_prefix("0X")) {
            U256::parse_radix(h, 16)?
        } else if let Some(b) = body.strip_prefix("0b").or_else(|| body.strip_prefix("0B")) {
            U256::parse_radix(b, 2)?
        } else if let Some(o) = body.strip_prefix("0o").or_else(|| body.strip_prefix("0O")) {
            U256::parse_radix(o, 8)?
        } else {
            U256::parse_radix(body, 10)?
        };
        Some(Self::from_parts(neg, mag))
    }
}

impl Ord for I256 {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        match (self.neg, other.neg) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            (false, false) => self.mag.cmp(&other.mag),
            (true, true) => other.mag.cmp(&self.mag),
        }
    }
}

impl PartialOrd for I256 {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq<i128> for I256 {
    fn eq(&self, other: &i128) -> bool {
        *self == Self::from_i128(*other)
    }
}

impl PartialOrd<i128> for I256 {
    fn partial_cmp(&self, other: &i128) -> Option<std::cmp::Ordering> {
        Some(self.cmp(&Self::from_i128(*other)))
    }
}

impl PartialEq<I256> for i128 {
    fn eq(&self, other: &I256) -> bool {
        I256::from_i128(*self) == *other
    }
}

impl PartialOrd<I256> for i128 {
    fn partial_cmp(&self, other: &I256) -> Option<std::cmp::Ordering> {
        Some(I256::from_i128(*self).cmp(other))
    }
}

impl TryFrom<I256> for u64 {
    type Error = ();
    fn try_from(v: I256) -> Result<Self, ()> {
        if v.neg || v.mag.hi != 0 {
            return Err(());
        }
        Self::try_from(v.mag.lo).map_err(|_| ())
    }
}

impl TryFrom<I256> for i64 {
    type Error = ();
    fn try_from(v: I256) -> Result<Self, ()> {
        i128::try_from(v).and_then(|n| Self::try_from(n).map_err(|_| ()))
    }
}

impl TryFrom<I256> for u128 {
    type Error = ();
    fn try_from(v: I256) -> Result<Self, ()> {
        if v.neg || v.mag.hi != 0 {
            Err(())
        } else {
            Ok(v.mag.lo)
        }
    }
}

impl TryFrom<I256> for i128 {
    type Error = ();
    fn try_from(v: I256) -> Result<Self, ()> {
        if v.mag.hi != 0 {
            return Err(());
        }
        if v.neg {
            if v.mag.lo == (1u128 << 127) {
                Ok(Self::MIN)
            } else if v.mag.lo < (1u128 << 127) {
                Ok(-(v.mag.lo as Self))
            } else {
                Err(())
            }
        } else {
            Self::try_from(v.mag.lo).map_err(|_| ())
        }
    }
}

impl TryFrom<I256> for usize {
    type Error = ();
    fn try_from(v: I256) -> Result<Self, ()> {
        u64::try_from(v).and_then(|n| Self::try_from(n).map_err(|_| ()))
    }
}

impl std::fmt::Display for I256 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.neg {
            f.write_str("-")?;
        }
        std::fmt::Display::fmt(&self.mag, f)
    }
}

/// Exact reduced rational number (`den > 0`) using overflow-checked `I256` arithmetic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Rat {
    num: I256,
    den: I256,
}

impl Rat {
    const ZERO: Self = Self {
        num: I256::ZERO,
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

    fn new(mut num: I256, mut den: I256) -> Result<Self, KernelError> {
        if den.is_zero() {
            return Err(invalid("rational division by zero"));
        }
        if den.is_neg() {
            num = num.neg();
            den = den.neg();
        }
        if num.is_zero() {
            return Ok(Self::ZERO);
        }
        let g = num.gcd(den);
        Ok(Self {
            num: num
                .checked_div(g)
                .ok_or_else(|| invalid("rat gcd div failed"))?,
            den: den
                .checked_div(g)
                .ok_or_else(|| invalid("rat gcd div failed"))?,
        })
    }

    fn neg(self) -> Result<Self, KernelError> {
        Ok(Self {
            num: self.num.neg(),
            den: self.den,
        })
    }

    fn abs(self) -> Result<Self, KernelError> {
        Ok(Self {
            num: self.num.abs(),
            den: self.den,
        })
    }

    fn add(self, rhs: Self) -> Result<Self, KernelError> {
        let g = self.den.gcd(rhs.den);
        let rhs_den_g = rhs
            .den
            .checked_div(g)
            .ok_or_else(|| invalid("rat add gcd failed"))?;
        let self_den_g = self
            .den
            .checked_div(g)
            .ok_or_else(|| invalid("rat add gcd failed"))?;
        let a = self
            .num
            .checked_mul(rhs_den_g)
            .ok_or_else(|| invalid("rat add overflow"))?;
        let b = rhs
            .num
            .checked_mul(self_den_g)
            .ok_or_else(|| invalid("rat add overflow"))?;
        let num = a
            .checked_add(b)
            .ok_or_else(|| invalid("rat add overflow"))?;
        let den = self
            .den
            .checked_mul(rhs_den_g)
            .ok_or_else(|| invalid("rat add den overflow"))?;
        Self::new(num, den)
    }

    fn sub(self, rhs: Self) -> Result<Self, KernelError> {
        self.add(rhs.neg()?)
    }

    fn mul(self, rhs: Self) -> Result<Self, KernelError> {
        if self.num.is_zero() || rhs.num.is_zero() {
            return Ok(Self::ZERO);
        }
        let g1 = self.num.gcd(rhs.den);
        let g2 = rhs.num.gcd(self.den);
        let num = self
            .num
            .checked_div(g1)
            .and_then(|a| rhs.num.checked_div(g2).and_then(|b| a.checked_mul(b)))
            .ok_or_else(|| invalid("rat mul overflow"))?;
        let den = self
            .den
            .checked_div(g2)
            .and_then(|a| rhs.den.checked_div(g1).and_then(|b| a.checked_mul(b)))
            .ok_or_else(|| invalid("rat mul den overflow"))?;
        Self::new(num, den)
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
}

/// Parses and deterministically verifies a hole-free Alethe proof certificate against the
/// obligation's signature `sig`.
///
/// Every `assume` formula, `step` clause and `:args` term is first checked to be
/// well-sorted under `sig` (see [`crate::sorts`]); only then does any rule checker run.
///
/// The kernel accepts exactly what the built-in Tier 0 prover emits:
/// - Commands: `assume` and `step`.
/// - Rules: `refl`, `resolution` (with or without `:args` pivots), `la_generic` (exact rational
///   Farkas combination, in premise form and in Alethe clause tautology form) and `bounds_elim`.
///
/// Any `hole`, `trust`, `trust_f`, `oracle`, `sorry`, `admit`, or other rule is
/// strictly rejected.
pub fn check_alethe_proof(
    cert_src: &str,
    sig: &Signature,
) -> Result<CheckedCertificate, KernelError> {
    check_signature(sig)?;
    let exprs = parse_sexprs(cert_src)?;
    if exprs.is_empty() {
        return Err(KernelError {
            reason: UnknownReason::CertificateInvalid,
            message: "empty proof certificate".to_string(),
        });
    }

    let mut env: BTreeMap<String, SExpr> = BTreeMap::new();
    let mut assumption_count = 0usize;
    let mut assumptions: Vec<SExpr> = Vec::new();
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
                    return Err(invalid("`assume` requires `(assume <id> <formula>)`"));
                }
                let id = items[1]
                    .as_atom()
                    .ok_or_else(|| invalid("`assume` id must be an atom"))?
                    .to_string();
                let formula = items[2].clone();
                check_clause_sorts(&formula, sig)?;
                assumptions.push(formula.clone());
                env.insert(id, formula);
                assumption_count += 1;
            }
            "step" => {
                if items.len() < 5 {
                    return Err(invalid(
                        "`step` requires `(step <id> <clause> :rule <name> ...)`",
                    ));
                }
                let id = items[1]
                    .as_atom()
                    .ok_or_else(|| invalid("`step` id must be an atom"))?
                    .to_string();
                let clause = items[2].clone();
                let mut rule: Option<&str> = None;
                let mut premise_ids: Vec<&str> = Vec::new();
                let mut args: Vec<SExpr> = Vec::new();

                let mut idx = 3;
                while idx < items.len() {
                    let kw = items[idx].as_atom().ok_or_else(|| {
                        invalid("expected keyword (`:rule`, `:premises`, `:args`)")
                    })?;
                    if idx + 1 >= items.len() {
                        return Err(invalid(&format!("missing value after `{kw}`")));
                    }
                    match kw {
                        ":rule" => {
                            rule = items[idx + 1].as_atom();
                        }
                        ":premises" => {
                            let plist = items[idx + 1]
                                .as_list()
                                .ok_or_else(|| invalid("`:premises` must be a list of step IDs"))?;
                            for p in plist {
                                let pid = p
                                    .as_atom()
                                    .ok_or_else(|| invalid("premise ID must be an atom"))?;
                                premise_ids.push(pid);
                            }
                        }
                        ":args" => {
                            let alist = items[idx + 1]
                                .as_list()
                                .ok_or_else(|| invalid("`:args` must be a list"))?;
                            args.extend(alist.iter().cloned());
                        }
                        other => {
                            return Err(invalid(&format!("unsupported step attribute `{other}`")));
                        }
                    }
                    idx += 2;
                }

                let rule_name =
                    rule.ok_or_else(|| invalid(&format!("step `{id}` missing `:rule`")))?;

                // Hard rejection of holes, trust steps, and external oracles.
                if matches!(
                    rule_name,
                    "hole" | "trust" | "trust_f" | "oracle" | "sorry" | "admit"
                ) {
                    return Err(KernelError {
                        reason: UnknownReason::CertificateHoleRejected,
                        message: format!(
                            "step `{id}` uses forbidden unverified rule `{rule_name}`"
                        ),
                    });
                }

                // Well-sortedness comes before any rule checker sees the step.
                check_clause_sorts(&clause, sig)?;
                for arg in &args {
                    check_arg_sorts(arg, sig)?;
                }

                let mut premises = Vec::with_capacity(premise_ids.len());
                for pid in &premise_ids {
                    let p = env.get(*pid).ok_or_else(|| {
                        invalid(&format!("step `{id}` references unknown premise `{pid}`"))
                    })?;
                    premises.push(p);
                }
                verify_rule(rule_name, &clause, &premises, &args, sig)?;

                if is_false_clause(&clause) {
                    derived_false = true;
                }
                env.insert(id, clause);
                step_count += 1;
            }
            other => {
                return Err(invalid(&format!("unsupported Alethe command `{other}`")));
            }
        }
    }

    if !derived_false {
        return Err(invalid(
            "certificate did not derive empty clause `(cl)` / `false`",
        ));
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
        assumptions,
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

pub(crate) fn clause_literals(expr: &SExpr) -> Vec<SExpr> {
    if let SExpr::List(xs) = expr
        && xs.first().and_then(SExpr::as_atom) == Some("cl")
    {
        return xs[1..].to_vec();
    }
    vec![expr.clone()]
}

fn make_not(e: &SExpr) -> SExpr {
    SExpr::List(vec![SExpr::Atom("not".into()), e.clone()])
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

fn is_complementary(a: &SExpr, b: &SExpr) -> bool {
    is_negation_of(a, b) || is_negation_of(b, a)
}

fn verify_rule(
    rule: &str,
    clause: &SExpr,
    premises: &[&SExpr],
    args: &[SExpr],
    sig: &Signature,
) -> Result<(), KernelError> {
    match rule {
        "refl" => {
            if let SExpr::List(xs) = unwrap_cl(clause)
                && xs.len() == 3
                && xs[0].as_atom() == Some("=")
                && xs[1] == xs[2]
            {
                return Ok(());
            }
            Err(invalid("`refl` requires `(= x x)`"))
        }
        "resolution" => verify_resolution(clause, premises, args),
        "la_generic" => verify_la_generic(clause, premises, args, sig),
        "bounds_elim" => verify_bounds_elim(clause, premises, args),
        other => Err(KernelError {
            reason: UnknownReason::CertificateInvalid,
            message: format!("undocumented Alethe rule `{other}` rejected by trout-kernel"),
        }),
    }
}

/// Multi-premise propositional resolution (`resolution`).
/// Supports both explicit Alethe `:args (pivot polarity ...)` and implicit binary/chain pivoting.
fn verify_resolution(
    clause: &SExpr,
    premises: &[&SExpr],
    args: &[SExpr],
) -> Result<(), KernelError> {
    if premises.len() < 2 {
        return Err(invalid("`resolution` requires at least 2 premises"));
    }

    let mut acc = clause_literals(premises[0]);
    let has_explicit_pivots = !args.is_empty() && args.len() == (premises.len() - 1) * 2;

    for (step_idx, prem) in premises[1..].iter().enumerate() {
        let p_lits = clause_literals(prem);
        if has_explicit_pivots {
            let pivot = &args[step_idx * 2];
            let pol = args[step_idx * 2 + 1].as_atom().unwrap_or("");
            let (in_acc, in_prem) = if pol == "true" {
                (pivot.clone(), make_not(pivot))
            } else if pol == "false" {
                (make_not(pivot), pivot.clone())
            } else {
                return Err(invalid(
                    "`resolution` pivot polarity must be `true` or `false`",
                ));
            };

            let acc_pos = acc.iter().position(|l| l == &in_acc);
            let prem_pos = p_lits.iter().position(|l| l == &in_prem);
            if let (Some(_), Some(_)) = (acc_pos, prem_pos) {
                acc.retain(|l| l != &in_acc);
                for l in p_lits {
                    if l != in_prem && !acc.contains(&l) {
                        acc.push(l);
                    }
                }
            } else {
                return Err(invalid("`resolution` explicit pivot not found in clauses"));
            }
        } else {
            // Implicit complementary literal pivot search
            let mut found: Option<(SExpr, SExpr)> = None;
            for a in &acc {
                for b in &p_lits {
                    if is_complementary(a, b) {
                        found = Some((a.clone(), b.clone()));
                        break;
                    }
                }
                if found.is_some() {
                    break;
                }
            }
            let Some((la, lb)) = found else {
                return Err(invalid("`resolution` premises have no complementary pivot"));
            };
            acc.retain(|l| l != &la);
            for l in p_lits {
                if l != lb && !acc.contains(&l) {
                    acc.push(l);
                }
            }
        }
    }

    let derived_lits = clause_literals(clause);
    if acc.is_empty() && is_false_clause(clause) {
        return Ok(());
    }
    // Every unresolved literal in `acc` MUST appear in `derived_lits`.
    if acc.iter().all(|l| derived_lits.contains(l)) {
        Ok(())
    } else {
        Err(invalid(
            "`resolution` conclusion is missing an unresolved literal",
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IneqKind {
    /// `lhs - rhs <= 0`
    Le,
    /// `lhs - rhs < 0`
    Lt,
    /// `lhs - rhs >= 0` (equivalently `rhs - lhs <= 0`)
    Ge,
    /// `lhs - rhs > 0` (equivalently `rhs - lhs < 0`)
    Gt,
    /// `lhs - rhs == 0`
    Eq,
}

/// Verifies an exact rational Farkas linear-arithmetic contradiction (`la_generic`):
/// - Premise form (`!premises.is_empty()`): premises are contradictory inequalities, derives `(cl)`.
/// - Alethe clause tautology form (`premises.is_empty()`): `(cl L1 ... Lk)` with `:args (w1 ... wk)`
///   proves the disjunction by showing `(!L1) /\ ... /\ (!Lk)` has a sound Farkas contradiction.
fn verify_la_generic(
    clause: &SExpr,
    premises: &[&SExpr],
    args: &[SExpr],
    sig: &Signature,
) -> Result<(), KernelError> {
    let target_ineqs: Vec<SExpr> = if !premises.is_empty() {
        if !is_false_clause(clause) {
            return Err(invalid(
                "`la_generic` with premises must derive `false` / `(cl)`",
            ));
        }
        premises.iter().map(|p| unwrap_cl(p).clone()).collect()
    } else {
        // Clause tautology form: negate every literal in `(cl L1 ... Lk)`
        clause_literals(clause)
            .into_iter()
            .map(|lit| negate_for_farkas(&lit))
            .collect::<Result<Vec<_>, _>>()?
    };

    if target_ineqs.is_empty() {
        return Err(invalid("`la_generic` requires at least one inequality"));
    }

    // If `:args` is omitted, default weights to 1;
    // otherwise length must match exactly.
    let weights: Vec<Rat> = if args.is_empty() {
        vec![Rat::from_int(1); target_ineqs.len()]
    } else if args.len() == target_ineqs.len() {
        args.iter().map(parse_rat).collect::<Result<Vec<_>, _>>()?
    } else {
        return Err(invalid(
            "`la_generic` weight count must match inequality count",
        ));
    };

    // Check exact Farkas combination; try normal Eq sign first, then negated Eq sign (since `(-w)*0 == 0`).
    try_farkas_combination(&target_ineqs, &weights, false, sig)
        .or_else(|_| try_farkas_combination(&target_ineqs, &weights, true, sig))
}

fn try_farkas_combination(
    target_ineqs: &[SExpr],
    weights: &[Rat],
    negate_eq: bool,
    sig: &Signature,
) -> Result<(), KernelError> {
    let mut coeffs: BTreeMap<String, Rat> = BTreeMap::new();
    let mut const_lhs = Rat::ZERO; // normalized form: sum(c_i * x_i) + const_lhs <= 0 (or < 0)
    let mut strict = false;

    for (ineq, w) in target_ineqs.iter().zip(weights.iter().copied()) {
        if w.is_zero() {
            continue;
        }
        let (kind, vars, c_lhs) = parse_linear_rel(ineq, sig)?;
        // Determine sound multiplier for `vars + c_lhs <= 0` (or `< 0`):
        // - `<=` / `<`: strictly positive `+|w|` preserves `<= 0` / `< 0`
        // - `>=` / `>`: strictly negative `-|w|` flips `>= 0` / `> 0` into `<= 0` / `< 0`
        // - `=`: any nonzero rational preserves `== 0`
        let scale = match kind {
            IneqKind::Le => w.abs()?,
            IneqKind::Lt => {
                strict = true;
                w.abs()?
            }
            IneqKind::Ge => w.abs()?.neg()?,
            IneqKind::Gt => {
                strict = true;
                w.abs()?.neg()?
            }
            IneqKind::Eq => {
                if negate_eq {
                    w.neg()?
                } else {
                    w
                }
            }
        };

        for (v, c) in vars {
            let scaled = c.mul(scale)?;
            let entry = coeffs.entry(v).or_insert(Rat::ZERO);
            *entry = entry.add(scaled)?;
        }
        const_lhs = const_lhs.add(c_lhs.mul(scale)?)?;
    }

    for (var, c) in &coeffs {
        if !c.is_zero() {
            return Err(invalid(&format!(
                "`la_generic` variable `{var}` did not cancel (residual {}/{})",
                c.num, c.den
            )));
        }
    }

    // Normalized sum is `const_lhs <= 0` (or `const_lhs < 0` when `strict`).
    // Contradiction holds iff `const_lhs > 0` OR (`strict` && `const_lhs >= 0`).
    if const_lhs.is_pos() || (strict && !const_lhs.is_neg()) {
        Ok(())
    } else {
        Err(invalid(&format!(
            "`la_generic` combination `{}/{} {} 0` is not a contradiction",
            const_lhs.num,
            const_lhs.den,
            if strict { "<" } else { "<=" }
        )))
    }
}

/// Negates an Alethe clause literal `L` into its contradictory relation `!L`.
fn negate_for_farkas(lit: &SExpr) -> Result<SExpr, KernelError> {
    if let SExpr::List(xs) = lit
        && xs.len() == 2
        && xs[0].as_atom() == Some("not")
    {
        return Ok(xs[1].clone());
    }
    let SExpr::List(xs) = lit else {
        return Err(invalid("`la_generic` literal must be a relation"));
    };
    if xs.len() != 3 {
        return Err(invalid("`la_generic` literal must be `(op lhs rhs)`"));
    }
    let neg_op = match xs[0].as_atom() {
        Some("<=") => ">",
        Some("<") => ">=",
        Some(">=") => "<",
        Some(">") => "<=",
        other => {
            return Err(invalid(&format!(
                "`la_generic` cannot negate operator `{other:?}`"
            )));
        }
    };
    Ok(SExpr::List(vec![
        SExpr::Atom(neg_op.into()),
        xs[1].clone(),
        xs[2].clone(),
    ]))
}

/// Parses `(op lhs rhs)` into `(IneqKind, vars, const_lhs)` where `lhs - rhs = vars + const_lhs`.
fn parse_linear_rel(
    expr: &SExpr,
    sig: &Signature,
) -> Result<(IneqKind, BTreeMap<String, Rat>, Rat), KernelError> {
    let SExpr::List(xs) = expr else {
        return Err(invalid("linear relation must be a list"));
    };
    if xs.len() != 3 {
        return Err(invalid("linear relation must be `(op lhs rhs)`"));
    }
    let op = xs[0]
        .as_atom()
        .ok_or_else(|| invalid("missing linear relation operator"))?;
    let kind = match op {
        "<=" => IneqKind::Le,
        "<" => IneqKind::Lt,
        ">=" => IneqKind::Ge,
        ">" => IneqKind::Gt,
        "=" => IneqKind::Eq,
        _ => return Err(invalid(&format!("unsupported linear operator `{op}`"))),
    };
    let (mut vars, lhs_k) = parse_linear_term(&xs[1], sig)?;
    let (rhs_vars, rhs_k) = parse_linear_term(&xs[2], sig)?;
    for (v, c) in rhs_vars {
        let entry = vars.entry(v).or_insert(Rat::ZERO);
        *entry = entry.sub(c)?;
    }
    let c_lhs = lhs_k.sub(rhs_k)?;
    Ok((kind, vars, c_lhs))
}

/// Parses a linear `Int`/`Real` term. Only numeric literals are constants, and only
/// numeric-sorted symbols and applications are variables: `true`, `false` and any other
/// non-numeric term are rejected.
fn parse_linear_term(
    expr: &SExpr,
    sig: &Signature,
) -> Result<(BTreeMap<String, Rat>, Rat), KernelError> {
    match expr {
        SExpr::Atom(s) => {
            if literal_sort(s).is_some() {
                Ok((BTreeMap::new(), parse_rat_atom(s)?))
            } else {
                require_numeric(expr, sig)?;
                let mut m = BTreeMap::new();
                m.insert(s.clone(), Rat::from_int(1));
                Ok((m, Rat::ZERO))
            }
        }
        SExpr::List(xs) if !xs.is_empty() => {
            let op = xs[0]
                .as_atom()
                .ok_or_else(|| invalid("expected term operator"))?;
            match op {
                "-" if xs.len() == 2 => {
                    let (m, k) = parse_linear_term(&xs[1], sig)?;
                    let mut out = BTreeMap::new();
                    for (v, c) in m {
                        out.insert(v, c.neg()?);
                    }
                    Ok((out, k.neg()?))
                }
                "/" if xs.len() == 3 => {
                    let r = parse_rat(expr)?;
                    Ok((BTreeMap::new(), r))
                }
                "+" => {
                    let mut acc_m: BTreeMap<String, Rat> = BTreeMap::new();
                    let mut acc_k = Rat::ZERO;
                    for sub in &xs[1..] {
                        let (m, k) = parse_linear_term(sub, sig)?;
                        for (v, c) in m {
                            let e = acc_m.entry(v).or_insert(Rat::ZERO);
                            *e = e.add(c)?;
                        }
                        acc_k = acc_k.add(k)?;
                    }
                    Ok((acc_m, acc_k))
                }
                "-" if xs.len() == 3 => {
                    let (mut m1, k1) = parse_linear_term(&xs[1], sig)?;
                    let (m2, k2) = parse_linear_term(&xs[2], sig)?;
                    for (v, c) in m2 {
                        let e = m1.entry(v).or_insert(Rat::ZERO);
                        *e = e.sub(c)?;
                    }
                    Ok((m1, k1.sub(k2)?))
                }
                "*" if xs.len() >= 3 => {
                    let (mut acc_m, mut acc_k) = parse_linear_term(&xs[1], sig)?;
                    for sub in &xs[2..] {
                        let (m2, k2) = parse_linear_term(sub, sig)?;
                        if acc_m.is_empty() {
                            let mut out = BTreeMap::new();
                            for (v, c) in m2 {
                                out.insert(v, c.mul(acc_k)?);
                            }
                            acc_m = out;
                            acc_k = acc_k.mul(k2)?;
                        } else if m2.is_empty() {
                            let mut out = BTreeMap::new();
                            for (v, c) in acc_m {
                                out.insert(v, c.mul(k2)?);
                            }
                            acc_m = out;
                            acc_k = acc_k.mul(k2)?;
                        } else {
                            return Err(invalid("nonlinear product in `la_generic`"));
                        }
                    }
                    Ok((acc_m, acc_k))
                }
                _ => {
                    // A numeric application `(f x)` is an opaque linear variable atom.
                    require_numeric(expr, sig)?;
                    let mut m = BTreeMap::new();
                    m.insert(expr.canonical(), Rat::from_int(1));
                    Ok((m, Rat::ZERO))
                }
            }
        }
        _ => Err(invalid("empty term list")),
    }
}

/// Reads a numeral, decimal or rational literal. Only atoms [`literal_sort`] classifies are
/// numbers: integer parsing alone would also read a declarable symbol such as `+5`.
fn parse_rat_atom(s: &str) -> Result<Rat, KernelError> {
    if literal_sort(s).is_none() {
        return Err(invalid(&format!("not a rational atom: `{s}`")));
    }
    if let Some(n) = I256::parse_dec(s) {
        return Ok(Rat::from_i256(n));
    }
    if let Some((num_s, den_s)) = s.split_once('/') {
        let num = I256::parse_dec(num_s)
            .ok_or_else(|| invalid(&format!("invalid rational numerator `{s}`")))?;
        let den = I256::parse_dec(den_s)
            .ok_or_else(|| invalid(&format!("invalid rational denominator `{s}`")))?;
        return Rat::new(num, den);
    }
    if let Some((int_part, frac_part)) = s.split_once('.') {
        let neg = int_part.starts_with('-');
        let digits = format!("{}{}", int_part.trim_start_matches('-'), frac_part);
        let num =
            I256::parse_dec(&digits).ok_or_else(|| invalid(&format!("invalid decimal `{s}`")))?;
        let den = I256::pow10(frac_part.len() as u32)
            .ok_or_else(|| invalid("decimal denominator overflow"))?;
        let signed_num = if neg { num.neg() } else { num };
        return Rat::new(signed_num, den);
    }
    Err(invalid(&format!("not a rational atom: `{s}`")))
}

fn parse_rat(sexpr: &SExpr) -> Result<Rat, KernelError> {
    match sexpr {
        SExpr::Atom(s) => parse_rat_atom(s),
        SExpr::List(xs) if xs.len() == 2 && xs[0].as_atom() == Some("-") => {
            parse_rat(&xs[1])?.neg()
        }
        SExpr::List(xs) if xs.len() == 3 && xs[0].as_atom() == Some("/") => {
            let a = parse_rat(&xs[1])?;
            let b = parse_rat(&xs[2])?;
            if b.is_zero() {
                return Err(invalid("division by zero in rational"));
            }
            let inv_b = Rat::new(b.den, b.num)?;
            a.mul(inv_b)
        }
        _ => Err(invalid("expected rational S-expression")),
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
    let lo = parse_i256(&args[0])?;
    let hi = parse_i256(&args[1])?;
    let min_v = parse_i256(&args[2])?;
    let max_v = parse_i256(&args[3])?;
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

/// Reads an integer numeral into exact 256-bit signed precision.
fn parse_i256(sexpr: &SExpr) -> Result<I256, KernelError> {
    match sexpr {
        SExpr::Atom(s) if literal_sort(s) == Some(Sort::Int) => {
            I256::parse_dec(s).ok_or_else(|| invalid(&format!("integer atom out of range: `{s}`")))
        }
        SExpr::Atom(s) => Err(invalid(&format!("expected integer atom, found `{s}`"))),
        SExpr::List(xs) if xs.len() == 2 && xs[0].as_atom() == Some("-") => {
            Ok(parse_i256(&xs[1])?.neg())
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
        } else if b == b'"' {
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            tokens.push(src[start..i].to_string());
        } else if b == b'|' {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i] != b'|' {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
            tokens.push(src[start..i].to_string());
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

#[cfg(test)]
mod tests {
    use super::*;

    fn term(src: &str) -> SExpr {
        parse_sexprs(src).expect("term parses").remove(0)
    }

    fn sig() -> Signature {
        let mut sig = Signature::default();
        sig.consts.insert("x".into(), Sort::Int);
        sig.consts.insert("p".into(), Sort::Bool);
        sig
    }

    // These parsers also run on terms the sort pass has accepted, such as the sides of a
    // Boolean `=`, so they must check sorts themselves rather than read any atom as a variable.
    #[test]
    fn arithmetic_parsing_accepts_only_numeric_terms() {
        let sig = sig();
        for ok in ["x", "(+ x 1)", "(* 2 x)", "-3", "3/2", "(ite p x 0)"] {
            assert!(parse_linear_term(&term(ok), &sig).is_ok(), "{ok}");
        }
        for bad in [
            "p",
            "true",
            "false",
            "(+ x p)",
            "(not p)",
            "y",
            "(ite p p p)",
        ] {
            assert!(parse_linear_term(&term(bad), &sig).is_err(), "{bad}");
        }
        assert!(parse_linear_rel(&term("(= p true)"), &sig).is_err());
        // A numeral too large for the kernel is an error, never a variable.
        // A declarable symbol that `i128::from_str` would read is never a number.
        for plus in ["+5", "+1.5", "1/+2", ".5", "-.5"] {
            assert!(parse_rat(&term(plus)).is_err(), "{plus}");
            assert!(parse_i256(&term(plus)).is_err(), "{plus}");
            assert!(parse_linear_term(&term(&format!("(/ {plus} 1)")), &sig).is_err());
        }
        let huge =
            "1000000000000000000000000000000000000000000000000000000000000000000000000000000";
        assert!(parse_linear_term(&term(huge), &sig).is_err());
    }

    #[test]
    fn i256_and_128bit_rat_boundaries() {
        let min_i128 = I256::from_i128(i128::MIN);
        let max_u128 = I256::from_u128(u128::MAX);
        assert_eq!(i128::try_from(min_i128), Ok(i128::MIN));
        assert_eq!(u128::try_from(max_u128), Ok(u128::MAX));
        assert!(u128::try_from(min_i128).is_err());
        assert!(i128::try_from(max_u128).is_err());
        assert_eq!(
            min_i128.neg().to_string(),
            "170141183460469231731687303715884105728"
        );
        assert_eq!(
            max_u128.to_string(),
            "340282366920938463463374607431768211455"
        );
        let sq = max_u128.checked_mul(max_u128).unwrap();
        let (q, r) = sq.div_rem(max_u128).unwrap();
        assert_eq!(q, max_u128);
        assert_eq!(r, I256::ZERO);
        assert!(sq.to_string().len() > 70);
        assert_eq!(
            I256::parse_trout_int("0xff_ff"),
            Some(I256::from_i128(0xffff))
        );
        assert_eq!(I256::parse_trout_int("0b1010"), Some(I256::from_i128(10)));
        assert_eq!(I256::parse_trout_int("0o77"), Some(I256::from_i128(63)));
        assert_eq!(I256::parse_trout_int("-42"), Some(I256::from_i128(-42)));
        assert_eq!(I256::pow10(3), Some(I256::from_i128(1000)));
        assert_eq!(
            min_i128.checked_sub(max_u128).unwrap().abs_string(),
            "510423550381407695195061911147652317183"
        );
        assert!(min_i128 < 0i128);
        assert!(0i128 < max_u128);
        assert_eq!(u64::try_from(I256::from_i128(42)), Ok(42));
        assert_eq!(i64::try_from(I256::from_i128(-42)), Ok(-42));
        assert_eq!(usize::try_from(I256::from_i128(7)), Ok(7));
        let r_min = parse_rat(&term("(- 170141183460469231731687303715884105728)")).unwrap();
        let r_max = parse_rat(&term("340282366920938463463374607431768211455")).unwrap();
        assert!(r_min.neg().unwrap().is_pos());
        assert!(r_max.add(r_min).unwrap().is_pos());
        assert_eq!(
            parse_i256(&term("340282366920938463463374607431768211455")).unwrap(),
            max_u128
        );
    }
}
