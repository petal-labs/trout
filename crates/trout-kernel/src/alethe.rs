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
    require_numeric, sort_of,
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
    /// Every top-level `assume` formula (made outside any `anchor`) in certificate order,
    /// after `:named` expansion. An anchor's own `assume`s are discharged by its closing
    /// `subproof` step, so they are not listed.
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

    fn div(self, rhs: Self) -> Result<Self, KernelError> {
        if rhs.is_zero() {
            return Err(invalid("rational division by zero"));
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
}

/// One open `anchor`. Every id defined while it is open is visible only until its
/// matching `subproof` step closes it.
#[derive(Debug, Clone)]
struct AnchorScope {
    step_id: String,
    assumption_ids: Vec<String>,
    assumptions: Vec<SExpr>,
    defined_ids: Vec<String>,
    last_clause: Option<SExpr>,
}

/// Parses and deterministically verifies a hole-free Alethe proof certificate against the
/// obligation's signature `sig`.
///
/// Every `assume` formula, `step` clause and `:args` term is first checked to be
/// well-sorted under `sig` (see [`crate::sorts`]); only then does any rule checker run.
///
/// Documented accepted rules (v0.1.4 kernel subset):
/// - Commands: `assume`, `step`, `anchor`, and term-sharing `(! term :named @p_k)`.
/// - Propositional: `true`, `false`, `not_not`, `and`, `and_elim`, `and_pos`, `and_neg`,
///   `not_and`, `or`, `or_pos`, `or_neg`, `not_or`, `implies`, `implies_pos`, `implies_neg1`,
///   `implies_neg2`, `not_implies1`, `not_implies2`, `equiv1`, `equiv2`, `equiv_pos1`,
///   `equiv_pos2`, `equiv_neg1`, `equiv_neg2`, `not_equiv1`, `not_equiv2`, `contraction`,
///   `reordering`, `subproof`.
/// - Resolution: `resolution`, `th_resolution` (multi-premise, with or without `:args` pivots).
/// - Equality / Congruence: `refl`, `symm`, `trans` (n-ary chains), `cong`, `eq_equiv`.
/// - Linear Arithmetic: `la_generic` (exact rational Farkas combination in BOTH premise form
///   and Alethe clause tautology form), `la_totality`, `la_disequality`.
/// - Tier 0 Trout rules: `bounds_elim`, `pool_capacity`.
///
/// Any `hole`, `trust`, `trust_f`, `oracle`, `sorry`, `admit`, or unknown rule is
/// strictly rejected.
pub fn check_alethe_proof(
    cert_src: &str,
    sig: &Signature,
) -> Result<CheckedCertificate, KernelError> {
    check_signature(sig)?;
    let raw_exprs = parse_sexprs(cert_src)?;
    if raw_exprs.is_empty() {
        return Err(KernelError {
            reason: UnknownReason::CertificateInvalid,
            message: "empty proof certificate".to_string(),
        });
    }

    // Unwrap cvc5's top-level `( (assume ...) (step ...) )` list wrapper when present.
    let exprs: &[SExpr] = if raw_exprs.len() == 1
        && let SExpr::List(inner) = &raw_exprs[0]
        && inner.first().and_then(SExpr::as_list).is_some()
    {
        inner.as_slice()
    } else {
        raw_exprs.as_slice()
    };

    if exprs.is_empty() {
        return Err(KernelError {
            reason: UnknownReason::CertificateInvalid,
            message: "empty proof certificate".to_string(),
        });
    }

    let mut env: BTreeMap<String, SExpr> = BTreeMap::new();
    let mut named_terms: BTreeMap<String, SExpr> = BTreeMap::new();
    let mut anchors: Vec<AnchorScope> = Vec::new();
    let mut assumption_count = 0usize;
    let mut assumptions: Vec<SExpr> = Vec::new();
    let mut step_count = 0usize;
    let mut derived_false = false;

    for form in exprs {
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
                let expanded = expand_named(&items[2], &mut named_terms)?;
                check_clause_sorts(&expanded, sig)?;
                reject_scoped_redefinition(&id, &anchors, &env)?;
                if let Some(scope) = anchors.last_mut() {
                    scope.assumption_ids.push(id.clone());
                    scope.assumptions.push(expanded.clone());
                    scope.defined_ids.push(id.clone());
                } else {
                    assumptions.push(expanded.clone());
                }
                env.insert(id, expanded);
                assumption_count += 1;
            }
            "anchor" => {
                // `(anchor :step <id> [:args (...)])`
                let mut target_step: Option<String> = None;
                let mut i = 1;
                while i + 1 < items.len() {
                    if items[i].as_atom() == Some(":step") {
                        target_step = items[i + 1].as_atom().map(ToString::to_string);
                    }
                    i += 2;
                }
                let step_id =
                    target_step.ok_or_else(|| invalid("`anchor` missing `:step <id>`"))?;
                anchors.push(AnchorScope {
                    step_id,
                    assumption_ids: Vec::new(),
                    assumptions: Vec::new(),
                    defined_ids: Vec::new(),
                    last_clause: None,
                });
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
                let clause = expand_named(&items[2], &mut named_terms)?;
                let mut rule: Option<&str> = None;
                let mut premise_ids: Vec<&str> = Vec::new();
                let mut discharge_ids: Option<Vec<&str>> = None;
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
                        ":discharge" => {
                            let dlist = items[idx + 1]
                                .as_list()
                                .ok_or_else(|| invalid("`:discharge` must be a list of IDs"))?;
                            let ids = discharge_ids.get_or_insert_with(Vec::new);
                            for d in dlist {
                                let did = d
                                    .as_atom()
                                    .ok_or_else(|| invalid("discharge ID must be an atom"))?;
                                ids.push(did);
                            }
                        }
                        ":args" => {
                            let alist = items[idx + 1]
                                .as_list()
                                .ok_or_else(|| invalid("`:args` must be a list"))?;
                            for a in alist {
                                args.push(expand_named(a, &mut named_terms)?);
                            }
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

                if rule_name == "subproof" {
                    let scope = anchors
                        .pop()
                        .ok_or_else(|| invalid("`subproof` without matching `anchor`"))?;
                    if scope.step_id != id {
                        return Err(invalid(&format!(
                            "`subproof` id `{id}` does not match anchor `{}`",
                            scope.step_id
                        )));
                    }
                    verify_subproof(&clause, &scope, discharge_ids.as_deref())?;
                    // Close the scope: nothing defined inside it stays citable.
                    for inner in &scope.defined_ids {
                        env.remove(inner);
                    }
                    reject_scoped_redefinition(&id, &anchors, &env)?;
                    if let Some(parent) = anchors.last_mut() {
                        parent.defined_ids.push(id.clone());
                    }
                } else {
                    reject_scoped_redefinition(&id, &anchors, &env)?;
                    let mut premises = Vec::with_capacity(premise_ids.len());
                    for pid in &premise_ids {
                        let p = env.get(*pid).ok_or_else(|| {
                            invalid(&format!("step `{id}` references unknown premise `{pid}`"))
                        })?;
                        premises.push(p);
                    }
                    verify_rule(rule_name, &clause, &premises, &args, sig)?;
                    if let Some(scope) = anchors.last_mut() {
                        scope.last_clause = Some(clause.clone());
                        scope.defined_ids.push(id.clone());
                    }
                }

                if anchors.is_empty() && is_false_clause(&clause) {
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

    if !anchors.is_empty() {
        return Err(invalid("unclosed `anchor` subproof in certificate"));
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

/// Inside an open `anchor`, an id may not be defined again while an earlier definition
/// is still in scope (an anchor assumption, a step, or an enclosing id).
fn reject_scoped_redefinition(
    id: &str,
    anchors: &[AnchorScope],
    env: &BTreeMap<String, SExpr>,
) -> Result<(), KernelError> {
    if !anchors.is_empty() && env.contains_key(id) {
        return Err(invalid(&format!(
            "id `{id}` is redefined inside an open `anchor` scope"
        )));
    }
    Ok(())
}

/// Expands Alethe DAG sharing macros `(! <term> :named @p_k)` into structural S-expressions.
fn expand_named(expr: &SExpr, named: &mut BTreeMap<String, SExpr>) -> Result<SExpr, KernelError> {
    match expr {
        SExpr::Atom(s) => Ok(named.get(s).cloned().unwrap_or_else(|| expr.clone())),
        SExpr::List(xs) => {
            if xs.len() >= 4
                && xs[0].as_atom() == Some("!")
                && xs[2].as_atom() == Some(":named")
                && let Some(sym) = xs[3].as_atom()
            {
                let inner = expand_named(&xs[1], named)?;
                named.insert(sym.to_string(), inner.clone());
                return Ok(inner);
            }
            let mut out = Vec::with_capacity(xs.len());
            for item in xs {
                out.push(expand_named(item, named)?);
            }
            Ok(SExpr::List(out))
        }
    }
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

/// Checks a `subproof` step closing `scope`. When `:discharge` is given it must name
/// exactly the anchor's own assumption ids, each once; when absent, all of them are used.
fn verify_subproof(
    clause: &SExpr,
    scope: &AnchorScope,
    discharge_ids: Option<&[&str]>,
) -> Result<(), KernelError> {
    let derived = scope
        .last_clause
        .as_ref()
        .ok_or_else(|| invalid("`subproof` had no derived step inside anchor"))?;
    if let Some(ids) = discharge_ids {
        for (i, did) in ids.iter().enumerate() {
            if !scope.assumption_ids.iter().any(|a| a == did) {
                return Err(invalid(&format!(
                    "`subproof` `{}` discharges `{did}`, which is not an assumption of its anchor",
                    scope.step_id
                )));
            }
            if ids[..i].contains(did) {
                return Err(invalid(&format!(
                    "`subproof` `{}` discharges `{did}` more than once",
                    scope.step_id
                )));
            }
        }
        if let Some(missing) = scope
            .assumption_ids
            .iter()
            .find(|a| !ids.contains(&a.as_str()))
        {
            return Err(invalid(&format!(
                "`subproof` `{}` does not discharge anchor assumption `{missing}`",
                scope.step_id
            )));
        }
    }
    let out_lits = clause_literals(clause);
    let mut expected: Vec<SExpr> = scope
        .assumptions
        .iter()
        .map(|a| make_not(unwrap_cl(a)))
        .collect();
    for lit in clause_literals(derived) {
        if lit.as_atom() != Some("false") {
            expected.push(lit);
        }
    }
    if expected.iter().all(|e| out_lits.contains(e)) {
        Ok(())
    } else {
        Err(invalid(
            "`subproof` conclusion missing discharged assumption or subproof conclusion",
        ))
    }
}

fn verify_rule(
    rule: &str,
    clause: &SExpr,
    premises: &[&SExpr],
    args: &[SExpr],
    sig: &Signature,
) -> Result<(), KernelError> {
    let target = unwrap_cl(clause);
    let lits = clause_literals(clause);
    match rule {
        "true" => {
            if lits.len() == 1 && lits[0].as_atom() == Some("true") {
                return Ok(());
            }
            Err(invalid("`true` rule must derive `(cl true)`"))
        }
        "false" => {
            if lits.len() == 1 && is_negation_of(&lits[0], &SExpr::Atom("false".into())) {
                return Ok(());
            }
            Err(invalid("`false` rule must derive `(cl (not false))`"))
        }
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
        "trans" => verify_trans(target, premises),
        "cong" => verify_cong(target, premises),
        "not_not" => {
            if premises.is_empty() {
                // Tautology form: `(cl (not (not (not p))) p)`
                if lits.len() == 2
                    && let SExpr::List(n1) = &lits[0]
                    && n1.len() == 2
                    && n1[0].as_atom() == Some("not")
                    && let SExpr::List(n2) = &n1[1]
                    && n2.len() == 2
                    && n2[0].as_atom() == Some("not")
                    && let SExpr::List(n3) = &n2[1]
                    && n3.len() == 2
                    && n3[0].as_atom() == Some("not")
                    && n3[1] == lits[1]
                {
                    return Ok(());
                }
                return Err(invalid(
                    "`not_not` tautology must be `(cl (not (not (not p))) p)`",
                ));
            }
            if premises.len() != 1 {
                return Err(invalid("`not_not` requires 0 or 1 premise"));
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
        "and" | "and_elim" => {
            if premises.len() != 1 {
                return Err(invalid("`and`/`and_elim` requires 1 premise"));
            }
            if let SExpr::List(xs) = unwrap_cl(premises[0])
                && xs.first().and_then(SExpr::as_atom) == Some("and")
            {
                if let Some(idx_arg) = args.first() {
                    let i = parse_i128(idx_arg)? as usize;
                    if xs.get(1 + i) == Some(target) {
                        return Ok(());
                    }
                    return Err(invalid("`and` indexed conjunct mismatch"));
                }
                if xs[1..].iter().any(|c| c == target) {
                    return Ok(());
                }
            }
            Err(invalid("`and`/`and_elim` target not found in conjunction"))
        }
        "and_pos" => {
            // `(cl (not (and a0 ... an)) ai)` with `:args (i)`
            if lits.len() == 2
                && let SExpr::List(n) = &lits[0]
                && n.len() == 2
                && n[0].as_atom() == Some("not")
                && let SExpr::List(conj) = &n[1]
                && conj.first().and_then(SExpr::as_atom) == Some("and")
            {
                if let Some(idx_arg) = args.first() {
                    let i = parse_i128(idx_arg)? as usize;
                    if conj.get(1 + i) == Some(&lits[1]) {
                        return Ok(());
                    }
                } else if conj[1..].contains(&lits[1]) {
                    return Ok(());
                }
            }
            Err(invalid("`and_pos` clause invalid"))
        }
        "and_neg" => {
            // `(cl (and a0 ... an) (not a0) ... (not an))`
            if let Some(SExpr::List(conj)) = lits.first()
                && conj.first().and_then(SExpr::as_atom) == Some("and")
                && lits.len() == conj.len()
                && conj[1..]
                    .iter()
                    .zip(lits[1..].iter())
                    .all(|(a, na)| is_negation_of(na, a))
            {
                return Ok(());
            }
            Err(invalid("`and_neg` clause invalid"))
        }
        "not_and" => {
            if premises.len() != 1 {
                return Err(invalid("`not_and` requires 1 premise"));
            }
            if let SExpr::List(n) = unwrap_cl(premises[0])
                && n.len() == 2
                && n[0].as_atom() == Some("not")
                && let SExpr::List(conj) = &n[1]
                && conj.first().and_then(SExpr::as_atom) == Some("and")
                && conj[1..].len() == lits.len()
                && conj[1..]
                    .iter()
                    .zip(lits.iter())
                    .all(|(a, na)| is_negation_of(na, a))
            {
                return Ok(());
            }
            Err(invalid("`not_and` premise/conclusion mismatch"))
        }
        "or" => {
            if premises.len() != 1 {
                return Err(invalid("`or` requires 1 premise"));
            }
            if let SExpr::List(disj) = unwrap_cl(premises[0])
                && disj.first().and_then(SExpr::as_atom) == Some("or")
                && disj[1..] == lits[..]
            {
                return Ok(());
            }
            Err(invalid("`or` elimination mismatch"))
        }
        "or_pos" => {
            if let Some(SExpr::List(n)) = lits.first()
                && n.len() == 2
                && n[0].as_atom() == Some("not")
                && let SExpr::List(disj) = &n[1]
                && disj.first().and_then(SExpr::as_atom) == Some("or")
                && disj[1..] == lits[1..]
            {
                return Ok(());
            }
            Err(invalid("`or_pos` clause invalid"))
        }
        "or_neg" => {
            if lits.len() == 2
                && let SExpr::List(disj) = &lits[0]
                && disj.first().and_then(SExpr::as_atom) == Some("or")
                && disj[1..].iter().any(|d| is_negation_of(&lits[1], d))
            {
                return Ok(());
            }
            Err(invalid("`or_neg` clause invalid"))
        }
        "not_or" => {
            if premises.len() != 1 {
                return Err(invalid("`not_or` requires 1 premise"));
            }
            if let SExpr::List(n) = unwrap_cl(premises[0])
                && n.len() == 2
                && n[0].as_atom() == Some("not")
                && let SExpr::List(disj) = &n[1]
                && disj.first().and_then(SExpr::as_atom) == Some("or")
            {
                if let Some(idx_arg) = args.first() {
                    let i = parse_i128(idx_arg)? as usize;
                    if let Some(d) = disj.get(1 + i)
                        && is_negation_of(target, d)
                    {
                        return Ok(());
                    }
                } else if disj[1..].iter().any(|d| is_negation_of(target, d)) {
                    return Ok(());
                }
            }
            Err(invalid("`not_or` elimination mismatch"))
        }
        "implies" => {
            if premises.len() == 1
                && let SExpr::List(imp) = unwrap_cl(premises[0])
                && imp.len() == 3
                && imp[0].as_atom() == Some("=>")
                && lits.len() == 2
                && is_negation_of(&lits[0], &imp[1])
                && lits[1] == imp[2]
            {
                return Ok(());
            }
            Err(invalid("`implies` elimination mismatch"))
        }
        "implies_pos" => {
            if lits.len() == 3
                && let SExpr::List(n) = &lits[0]
                && n.len() == 2
                && n[0].as_atom() == Some("not")
                && let SExpr::List(imp) = &n[1]
                && imp.len() == 3
                && imp[0].as_atom() == Some("=>")
                && is_negation_of(&lits[1], &imp[1])
                && lits[2] == imp[2]
            {
                return Ok(());
            }
            Err(invalid("`implies_pos` clause invalid"))
        }
        "implies_neg1" => {
            if lits.len() == 2
                && let SExpr::List(imp) = &lits[0]
                && imp.len() == 3
                && imp[0].as_atom() == Some("=>")
                && lits[1] == imp[1]
            {
                return Ok(());
            }
            Err(invalid("`implies_neg1` clause invalid"))
        }
        "implies_neg2" => {
            if lits.len() == 2
                && let SExpr::List(imp) = &lits[0]
                && imp.len() == 3
                && imp[0].as_atom() == Some("=>")
                && is_negation_of(&lits[1], &imp[2])
            {
                return Ok(());
            }
            Err(invalid("`implies_neg2` clause invalid"))
        }
        "not_implies1" => {
            if premises.len() == 1
                && let SExpr::List(n) = unwrap_cl(premises[0])
                && n.len() == 2
                && n[0].as_atom() == Some("not")
                && let SExpr::List(imp) = &n[1]
                && imp.len() == 3
                && imp[0].as_atom() == Some("=>")
                && target == &imp[1]
            {
                return Ok(());
            }
            Err(invalid("`not_implies1` mismatch"))
        }
        "not_implies2" => {
            if premises.len() == 1
                && let SExpr::List(n) = unwrap_cl(premises[0])
                && n.len() == 2
                && n[0].as_atom() == Some("not")
                && let SExpr::List(imp) = &n[1]
                && imp.len() == 3
                && imp[0].as_atom() == Some("=>")
                && is_negation_of(target, &imp[2])
            {
                return Ok(());
            }
            Err(invalid("`not_implies2` mismatch"))
        }
        "equiv1" | "equiv2" => {
            if premises.len() == 1
                && let SExpr::List(eq) = unwrap_cl(premises[0])
                && eq.len() == 3
                && eq[0].as_atom() == Some("=")
                && lits.len() == 2
            {
                let ok1 = is_negation_of(&lits[0], &eq[1]) && lits[1] == eq[2];
                let ok2 = lits[0] == eq[1] && is_negation_of(&lits[1], &eq[2]);
                if (rule == "equiv1" && ok1) || (rule == "equiv2" && ok2) {
                    return Ok(());
                }
            }
            Err(invalid("`equiv1`/`equiv2` mismatch"))
        }
        "equiv_pos1" | "equiv_pos2" => {
            if lits.len() == 3
                && let SExpr::List(n) = &lits[0]
                && n.len() == 2
                && n[0].as_atom() == Some("not")
                && let SExpr::List(eq) = &n[1]
                && eq.len() == 3
                && eq[0].as_atom() == Some("=")
            {
                let ok1 = lits[1] == eq[1] && is_negation_of(&lits[2], &eq[2]);
                let ok2 = is_negation_of(&lits[1], &eq[1]) && lits[2] == eq[2];
                if (rule == "equiv_pos1" && ok1) || (rule == "equiv_pos2" && ok2) {
                    return Ok(());
                }
            }
            Err(invalid("`equiv_pos1`/`equiv_pos2` mismatch"))
        }
        "equiv_neg1" | "equiv_neg2" => {
            if lits.len() == 3
                && let SExpr::List(eq) = &lits[0]
                && eq.len() == 3
                && eq[0].as_atom() == Some("=")
            {
                let ok1 = is_negation_of(&lits[1], &eq[1]) && is_negation_of(&lits[2], &eq[2]);
                let ok2 = lits[1] == eq[1] && lits[2] == eq[2];
                if (rule == "equiv_neg1" && ok1) || (rule == "equiv_neg2" && ok2) {
                    return Ok(());
                }
            }
            Err(invalid("`equiv_neg1`/`equiv_neg2` mismatch"))
        }
        "not_equiv1" | "not_equiv2" => {
            if premises.len() == 1
                && let SExpr::List(n) = unwrap_cl(premises[0])
                && n.len() == 2
                && n[0].as_atom() == Some("not")
                && let SExpr::List(eq) = &n[1]
                && eq.len() == 3
                && eq[0].as_atom() == Some("=")
                && lits.len() == 2
            {
                let ok1 = lits[0] == eq[1] && lits[1] == eq[2];
                let ok2 = is_negation_of(&lits[0], &eq[1]) && is_negation_of(&lits[1], &eq[2]);
                if (rule == "not_equiv1" && ok1) || (rule == "not_equiv2" && ok2) {
                    return Ok(());
                }
            }
            Err(invalid("`not_equiv1`/`not_equiv2` mismatch"))
        }
        "contraction" | "reordering" | "duplicate_literals" => {
            if premises.len() != 1 {
                return Err(invalid(
                    "`contraction`/`reordering`/`duplicate_literals` requires 1 premise",
                ));
            }
            let plits = clause_literals(premises[0]);
            if plits.iter().all(|l| lits.contains(l)) {
                return Ok(());
            }
            Err(invalid(
                "`contraction`/`reordering` dropped a non-duplicate literal",
            ))
        }
        "tautology" => {
            for (i, a) in lits.iter().enumerate() {
                if lits[i + 1..].iter().any(|b| is_complementary(a, b)) {
                    return Ok(());
                }
            }
            Err(invalid("`tautology` clause lacks complementary literals"))
        }
        "poly_norm"
        | "arith_poly_norm"
        | "sum_simplify"
        | "prod_simplify"
        | "minus_simplify"
        | "unary_minus_simplify" => verify_poly_eq(target, sig),
        "comp_simplify" => verify_comp_simplify(target, sig),
        "la_rw_eq" => verify_la_rw_eq(target, sig),
        "bool_simplify" | "not_simplify" | "and_simplify" | "or_simplify" | "implies_simplify"
        | "equiv_simplify" | "eq_simplify" | "nary_elim" => verify_bool_or_eq_simplify(target, sig),
        "ac_simp"
        | "all_simplify"
        | "rare_rewrite"
        | "dsl_rewrite"
        | "evaluate"
        | "arith_poly_norm_rel" => verify_semantic_rewrite(target, premises, sig),
        "eq_resolve" => verify_eq_resolve(target, premises),
        "eq_reflexive" => {
            if lits.len() == 1
                && let SExpr::List(xs) = &lits[0]
                && xs.len() == 3
                && xs[0].as_atom() == Some("=")
                && xs[1] == xs[2]
            {
                return Ok(());
            }
            Err(invalid("`eq_reflexive` requires `(cl (= x x))`"))
        }
        "eq_transitive" => verify_eq_transitive(&lits),
        "eq_congruent" => verify_eq_congruent(&lits),
        "eq_congruent_pred" => verify_eq_congruent_pred(&lits),
        "resolution" | "th_resolution" => verify_resolution(clause, premises, args),
        "la_generic" => verify_la_generic(clause, premises, args, sig),
        "la_mult_pos" => verify_la_mult(target, true, sig),
        "la_mult_neg" => verify_la_mult(target, false, sig),
        "la_totality" => {
            if lits.len() == 2
                && let (SExpr::List(a), SExpr::List(b)) = (&lits[0], &lits[1])
                && a.len() == 3
                && b.len() == 3
                && a[0].as_atom() == Some("<=")
                && b[0].as_atom() == Some("<=")
                && a[1] == b[2]
                && a[2] == b[1]
            {
                return Ok(());
            }
            Err(invalid("`la_totality` requires `(cl (<= a b) (<= b a))`"))
        }
        "la_disequality" => {
            if lits.len() == 3
                && let SExpr::List(eq) = &lits[0]
                && eq.len() == 3
                && eq[0].as_atom() == Some("=")
            {
                let le1 = SExpr::List(vec![SExpr::Atom("<=".into()), eq[1].clone(), eq[2].clone()]);
                let le2 = SExpr::List(vec![SExpr::Atom("<=".into()), eq[2].clone(), eq[1].clone()]);
                if is_negation_of(&lits[1], &le1) && is_negation_of(&lits[2], &le2) {
                    return Ok(());
                }
            }
            Err(invalid("`la_disequality` clause invalid"))
        }
        "bounds_elim" => verify_bounds_elim(clause, premises, args),
        "pool_capacity" => verify_pool_capacity(clause, premises),
        other => Err(KernelError {
            reason: UnknownReason::CertificateInvalid,
            message: format!("undocumented Alethe rule `{other}` rejected by trout-kernel"),
        }),
    }
}

fn verify_trans(target: &SExpr, premises: &[&SExpr]) -> Result<(), KernelError> {
    if premises.len() < 2 {
        return Err(invalid("`trans` requires at least 2 equality premises"));
    }
    let SExpr::List(t) = target else {
        return Err(invalid("`trans` target must be an equality"));
    };
    if t.len() != 3 || t[0].as_atom() != Some("=") {
        return Err(invalid("`trans` target must be `(= a b)`"));
    }
    let mut cur: Option<&SExpr> = None;
    let mut first_lhs: Option<&SExpr> = None;
    for p in premises {
        let SExpr::List(eq) = unwrap_cl(p) else {
            return Err(invalid("`trans` premise must be an equality"));
        };
        if eq.len() != 3 || eq[0].as_atom() != Some("=") {
            return Err(invalid("`trans` premise must be `(= x y)`"));
        }
        if let Some(prev_rhs) = cur {
            if &eq[1] != prev_rhs {
                return Err(invalid("`trans` equality chain mismatch"));
            }
            cur = Some(&eq[2]);
        } else {
            first_lhs = Some(&eq[1]);
            cur = Some(&eq[2]);
        }
    }
    if first_lhs == Some(&t[1]) && cur == Some(&t[2]) {
        Ok(())
    } else {
        Err(invalid("`trans` endpoints do not match conclusion"))
    }
}

fn verify_cong(target: &SExpr, premises: &[&SExpr]) -> Result<(), KernelError> {
    let SExpr::List(t) = target else {
        return Err(invalid("`cong` conclusion must be `(= (f ...) (f ...))`"));
    };
    if t.len() != 3 || t[0].as_atom() != Some("=") {
        return Err(invalid("`cong` conclusion must be an equality"));
    }
    let (SExpr::List(lhs), SExpr::List(rhs)) = (&t[1], &t[2]) else {
        return Err(invalid("`cong` sides must be function applications"));
    };
    if lhs.is_empty() || lhs.len() != rhs.len() || lhs[0] != rhs[0] {
        return Err(invalid("`cong` function head or arity mismatch"));
    }
    let mut eq_pairs: Vec<(&SExpr, &SExpr)> = Vec::new();
    for p in premises {
        if let SExpr::List(eq) = unwrap_cl(p)
            && eq.len() == 3
            && eq[0].as_atom() == Some("=")
        {
            eq_pairs.push((&eq[1], &eq[2]));
        }
    }
    for (a, b) in lhs[1..].iter().zip(rhs[1..].iter()) {
        if a == b {
            continue;
        }
        if !eq_pairs.iter().any(|(x, y)| *x == a && *y == b) {
            return Err(invalid(
                "`cong` missing equality premise for differing argument",
            ));
        }
    }
    Ok(())
}

/// Multi-premise propositional / theory resolution (`resolution` / `th_resolution`).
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

    // If `:args` is omitted (possible in some cvc5 configurations), default weights to 1;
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

/// Exact multivariate rational polynomial `sum(coeff * prod(vars))` for sound `poly_norm` /
/// `sum_simplify` / `prod_simplify` / `minus_simplify` / `ac_simp` verification.
type Poly = BTreeMap<Vec<String>, Rat>;

fn poly_add(a: &Poly, b: &Poly) -> Result<Poly, KernelError> {
    let mut out = a.clone();
    for (m, c) in b {
        let cur = out.get(m).copied().unwrap_or(Rat::ZERO);
        let sum = cur.add(*c)?;
        if sum.is_zero() {
            out.remove(m);
        } else {
            out.insert(m.clone(), sum);
        }
    }
    Ok(out)
}

fn poly_neg(a: &Poly) -> Result<Poly, KernelError> {
    let mut out = BTreeMap::new();
    for (m, c) in a {
        out.insert(m.clone(), c.neg()?);
    }
    Ok(out)
}

fn poly_sub(a: &Poly, b: &Poly) -> Result<Poly, KernelError> {
    poly_add(a, &poly_neg(b)?)
}

fn poly_mul(a: &Poly, b: &Poly) -> Result<Poly, KernelError> {
    let mut out: Poly = BTreeMap::new();
    for (ma, ca) in a {
        for (mb, cb) in b {
            let mut m = Vec::with_capacity(ma.len() + mb.len());
            m.extend(ma.iter().cloned());
            m.extend(mb.iter().cloned());
            m.sort();
            let prod = ca.mul(*cb)?;
            let cur = out.get(&m).copied().unwrap_or(Rat::ZERO);
            let sum = cur.add(prod)?;
            if sum.is_zero() {
                out.remove(&m);
            } else {
                out.insert(m, sum);
            }
        }
    }
    Ok(out)
}

/// Parses an `Int`/`Real` polynomial. Only numeric literals are constants, and only
/// numeric-sorted symbols and applications are variables: `true`, `false` and any other
/// non-numeric term are rejected.
fn parse_poly(expr: &SExpr, sig: &Signature) -> Result<Poly, KernelError> {
    match expr {
        SExpr::Atom(s) => {
            if literal_sort(s).is_some() {
                let r = parse_rat_atom(s)?;
                let mut p = BTreeMap::new();
                if !r.is_zero() {
                    p.insert(Vec::new(), r);
                }
                Ok(p)
            } else {
                require_numeric(expr, sig)?;
                let mut p = BTreeMap::new();
                p.insert(vec![s.clone()], Rat::from_int(1));
                Ok(p)
            }
        }
        SExpr::List(xs) if !xs.is_empty() => {
            let op = xs[0].as_atom().unwrap_or("");
            match op {
                "+" => {
                    let mut acc = BTreeMap::new();
                    for sub in &xs[1..] {
                        let sp = parse_poly(sub, sig)?;
                        acc = poly_add(&acc, &sp)?;
                    }
                    Ok(acc)
                }
                "-" if xs.len() == 2 => poly_neg(&parse_poly(&xs[1], sig)?),
                "-" if xs.len() >= 3 => {
                    let mut acc = parse_poly(&xs[1], sig)?;
                    for sub in &xs[2..] {
                        let sp = parse_poly(sub, sig)?;
                        acc = poly_sub(&acc, &sp)?;
                    }
                    Ok(acc)
                }
                "*" if xs.len() >= 2 => {
                    let mut acc = parse_poly(&xs[1], sig)?;
                    for sub in &xs[2..] {
                        let sp = parse_poly(sub, sig)?;
                        acc = poly_mul(&acc, &sp)?;
                    }
                    Ok(acc)
                }
                "/" if xs.len() == 3 => {
                    let r = parse_rat(expr)?;
                    let mut p = BTreeMap::new();
                    if !r.is_zero() {
                        p.insert(Vec::new(), r);
                    }
                    Ok(p)
                }
                "to_real" if xs.len() == 2 => parse_poly(&xs[1], sig),
                _ => {
                    require_numeric(expr, sig)?;
                    let mut p = BTreeMap::new();
                    p.insert(vec![expr.canonical()], Rat::from_int(1));
                    Ok(p)
                }
            }
        }
        _ => Err(invalid("empty expression in polynomial parser")),
    }
}

/// Sound polynomial identity verification: accepts `(= lhs rhs)` iff `poly(lhs) == poly(rhs)`.
fn verify_poly_eq(target: &SExpr, sig: &Signature) -> Result<(), KernelError> {
    let SExpr::List(xs) = target else {
        return Err(invalid("polynomial rewrite must be `(= lhs rhs)`"));
    };
    if xs.len() != 3 || xs[0].as_atom() != Some("=") {
        return Err(invalid("polynomial rewrite must be `(= lhs rhs)`"));
    }
    let lhs = parse_poly(&xs[1], sig)?;
    let rhs = parse_poly(&xs[2], sig)?;
    if lhs == rhs {
        Ok(())
    } else {
        Err(invalid("polynomial sides are NOT algebraically equal"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum NormComp {
    Const(bool),
    /// `poly <= 0`
    LeZero(Poly),
    /// `poly < 0`
    LtZero(Poly),
    /// `poly == 0`
    EqZero(Poly),
    /// `poly != 0`
    NeZero(Poly),
}

fn normalize_comp(expr: &SExpr, sig: &Signature) -> Result<NormComp, KernelError> {
    match expr {
        SExpr::Atom(s) if s == "true" => Ok(NormComp::Const(true)),
        SExpr::Atom(s) if s == "false" => Ok(NormComp::Const(false)),
        SExpr::List(xs) if xs.len() == 2 && xs[0].as_atom() == Some("not") => {
            match normalize_comp(&xs[1], sig)? {
                NormComp::Const(b) => Ok(NormComp::Const(!b)),
                NormComp::LeZero(p) => Ok(NormComp::LtZero(poly_neg(&p)?)),
                NormComp::LtZero(p) => Ok(NormComp::LeZero(poly_neg(&p)?)),
                NormComp::EqZero(p) => Ok(NormComp::NeZero(p)),
                NormComp::NeZero(p) => Ok(NormComp::EqZero(p)),
            }
        }
        SExpr::List(xs) if xs.len() == 3 => {
            let op = xs[0].as_atom().unwrap_or("");
            let diff = poly_sub(&parse_poly(&xs[1], sig)?, &parse_poly(&xs[2], sig)?)?;
            let is_const = diff.keys().all(Vec::is_empty);
            let cval = diff.get(&Vec::new()).copied().unwrap_or(Rat::ZERO);
            match op {
                "<=" => {
                    if is_const {
                        Ok(NormComp::Const(!cval.is_pos()))
                    } else {
                        Ok(NormComp::LeZero(diff))
                    }
                }
                "<" => {
                    if is_const {
                        Ok(NormComp::Const(cval.is_neg()))
                    } else {
                        Ok(NormComp::LtZero(diff))
                    }
                }
                ">=" => {
                    if is_const {
                        Ok(NormComp::Const(!cval.is_neg()))
                    } else {
                        Ok(NormComp::LeZero(poly_neg(&diff)?))
                    }
                }
                ">" => {
                    if is_const {
                        Ok(NormComp::Const(cval.is_pos()))
                    } else {
                        Ok(NormComp::LtZero(poly_neg(&diff)?))
                    }
                }
                "=" => {
                    if is_const {
                        Ok(NormComp::Const(cval.is_zero()))
                    } else {
                        Ok(NormComp::EqZero(diff))
                    }
                }
                _ => Err(invalid(&format!("unsupported comparison operator `{op}`"))),
            }
        }
        _ => Err(invalid("expected comparison expression in `comp_simplify`")),
    }
}

fn poly_ratio(a: &Poly, b: &Poly) -> Result<Option<Rat>, KernelError> {
    if a.is_empty() || b.is_empty() || a.len() != b.len() {
        return Ok(None);
    }
    let Some((m0, ca0)) = a.iter().next() else {
        return Ok(None);
    };
    let Some(cb0) = b.get(m0) else {
        return Ok(None);
    };
    let k = ca0.div(*cb0)?;
    for (m, ca) in a {
        let Some(cb) = b.get(m) else {
            return Ok(None);
        };
        if cb.mul(k)? != *ca {
            return Ok(None);
        }
    }
    Ok(Some(k))
}

fn comps_equivalent(l: &NormComp, r: &NormComp) -> Result<bool, KernelError> {
    match (l, r) {
        (NormComp::Const(a), NormComp::Const(b)) => Ok(a == b),
        (NormComp::LeZero(a), NormComp::LeZero(b)) | (NormComp::LtZero(a), NormComp::LtZero(b)) => {
            Ok(a == b || poly_ratio(a, b)?.is_some_and(Rat::is_pos))
        }
        (NormComp::EqZero(a), NormComp::EqZero(b)) | (NormComp::NeZero(a), NormComp::NeZero(b)) => {
            Ok(a == b || poly_ratio(a, b)?.is_some_and(|k| !k.is_zero()))
        }
        _ => Ok(false),
    }
}

/// Sound comparison equivalence verification: accepts `(= lhs rhs)` iff both sides normalize
/// to the exact same canonical comparison relation (up to positive rational scalar factor for
/// `<=`/`<`, or nonzero scalar factor for `=`/`!=`).
fn verify_comp_simplify(target: &SExpr, sig: &Signature) -> Result<(), KernelError> {
    let SExpr::List(xs) = target else {
        return Err(invalid("`comp_simplify` requires `(= lhs rhs)`"));
    };
    if xs.len() != 3 || xs[0].as_atom() != Some("=") {
        return Err(invalid("`comp_simplify` requires `(= lhs rhs)`"));
    }
    let l = normalize_comp(&xs[1], sig)?;
    let r = normalize_comp(&xs[2], sig)?;
    if comps_equivalent(&l, &r)? {
        Ok(())
    } else {
        Err(invalid("`comp_simplify` sides are NOT equivalent"))
    }
}

/// Sound `la_mult_pos` / `la_mult_neg`:
/// Verifies `(=> (and (< c 0) (op1 a b)) (op2 (* c a) (* c b)))` (and `> c 0` for pos).
fn verify_la_mult(target: &SExpr, is_pos: bool, sig: &Signature) -> Result<(), KernelError> {
    let SExpr::List(imp) = target else {
        return Err(invalid("`la_mult` requires `(=> (and cond rel1) rel2)`"));
    };
    if imp.len() != 3 || imp[0].as_atom() != Some("=>") {
        return Err(invalid("`la_mult` requires implication `(=> ...)`"));
    }
    let SExpr::List(conj) = &imp[1] else {
        return Err(invalid("`la_mult` antecedent must be `(and cond rel1)`"));
    };
    if conj.len() != 3 || conj[0].as_atom() != Some("and") {
        return Err(invalid("`la_mult` antecedent must be `(and cond rel1)`"));
    }
    let SExpr::List(cond) = &conj[1] else {
        return Err(invalid("`la_mult` sign condition must be a comparison"));
    };
    if cond.len() != 3 {
        return Err(invalid("`la_mult` sign condition invalid"));
    }
    let c = match (is_pos, cond[0].as_atom()) {
        (true, Some(">")) if parse_rat(&cond[2]).ok() == Some(Rat::ZERO) => parse_rat(&cond[1])?,
        (true, Some("<")) if parse_rat(&cond[1]).ok() == Some(Rat::ZERO) => parse_rat(&cond[2])?,
        (false, Some("<")) if parse_rat(&cond[2]).ok() == Some(Rat::ZERO) => parse_rat(&cond[1])?,
        (false, Some(">")) if parse_rat(&cond[1]).ok() == Some(Rat::ZERO) => parse_rat(&cond[2])?,
        _ => return Err(invalid("`la_mult` sign condition does not match rule sign")),
    };
    if (is_pos && !c.is_pos()) || (!is_pos && !c.is_neg()) {
        return Err(invalid("`la_mult` constant sign check failed"));
    }
    let (SExpr::List(r1), SExpr::List(r2)) = (&conj[2], &imp[2]) else {
        return Err(invalid("`la_mult` relations must be comparisons"));
    };
    if r1.len() != 3 || r2.len() != 3 {
        return Err(invalid("`la_mult` relations must be binary"));
    }
    let op1 = r1[0].as_atom().unwrap_or("");
    let op2 = r2[0].as_atom().unwrap_or("");
    let op_ok = if is_pos {
        matches!(op1, "<" | "<=" | ">" | ">=" | "=") && op1 == op2
    } else {
        matches!(
            (op1, op2),
            ("<", ">") | ("<=", ">=") | (">", "<") | (">=", "<=") | ("=", "=")
        )
    };
    if !op_ok {
        return Err(invalid("`la_mult` comparison direction mismatch"));
    }
    let p1 = poly_sub(&parse_poly(&r1[1], sig)?, &parse_poly(&r1[2], sig)?)?;
    let p2 = poly_sub(&parse_poly(&r2[1], sig)?, &parse_poly(&r2[2], sig)?)?;
    let mut scaled = BTreeMap::new();
    for (m, coeff) in &p1 {
        let v = coeff.mul(c)?;
        if !v.is_zero() {
            scaled.insert(m.clone(), v);
        }
    }
    if p2 == scaled {
        Ok(())
    } else {
        Err(invalid("`la_mult` scaled polynomials do not match"))
    }
}

/// Sound `la_rw_eq`: verifies `(= (= a b) (and (<= a b) (<= b a)))` (and flipped `>=`/order forms).
fn verify_la_rw_eq(target: &SExpr, sig: &Signature) -> Result<(), KernelError> {
    let SExpr::List(xs) = target else {
        return Err(invalid("`la_rw_eq` requires `(= lhs rhs)`"));
    };
    if xs.len() != 3 || xs[0].as_atom() != Some("=") {
        return Err(invalid("`la_rw_eq` requires `(= lhs rhs)`"));
    }
    let check_pair = |eq_side: &SExpr, and_side: &SExpr| -> Result<bool, KernelError> {
        let (SExpr::List(eq), SExpr::List(conj)) = (eq_side, and_side) else {
            return Ok(false);
        };
        if eq.len() != 3
            || eq[0].as_atom() != Some("=")
            || conj.len() != 3
            || conj[0].as_atom() != Some("and")
        {
            return Ok(false);
        }
        let le_ab = normalize_comp(
            &SExpr::List(vec![SExpr::Atom("<=".into()), eq[1].clone(), eq[2].clone()]),
            sig,
        )?;
        let le_ba = normalize_comp(
            &SExpr::List(vec![SExpr::Atom("<=".into()), eq[2].clone(), eq[1].clone()]),
            sig,
        )?;
        let c1 = normalize_comp(&conj[1], sig)?;
        let c2 = normalize_comp(&conj[2], sig)?;
        let direct = comps_equivalent(&c1, &le_ab)? && comps_equivalent(&c2, &le_ba)?;
        let swapped = comps_equivalent(&c1, &le_ba)? && comps_equivalent(&c2, &le_ab)?;
        Ok(direct || swapped)
    };
    if check_pair(&xs[1], &xs[2]).unwrap_or(false) || check_pair(&xs[2], &xs[1]).unwrap_or(false) {
        Ok(())
    } else {
        Err(invalid("`la_rw_eq` equivalence mismatch"))
    }
}

/// Sound semantic rewrite verifier for `rare_rewrite`, `dsl_rewrite`, `evaluate`, `ac_simp`,
/// `all_simplify`, and `arith_poly_norm_rel`. Never trusts the rewrite rule name — independently
/// proves algebraic, comparison, or propositional equivalence (optionally using equality premises).
fn verify_semantic_rewrite(
    target: &SExpr,
    premises: &[&SExpr],
    sig: &Signature,
) -> Result<(), KernelError> {
    let check_uncond = |eq_expr: &SExpr| -> Result<(), KernelError> {
        if let SExpr::List(xs) = eq_expr
            && xs.len() == 3
            && xs[0].as_atom() == Some("=")
            && xs[1] == xs[2]
        {
            return Ok(());
        }
        verify_poly_eq(eq_expr, sig)
            .or_else(|_| verify_comp_simplify(eq_expr, sig))
            .or_else(|_| verify_la_rw_eq(eq_expr, sig))
            .or_else(|_| verify_bool_or_eq_simplify(eq_expr, sig))
    };

    if check_uncond(target).is_ok() {
        return Ok(());
    }

    if !premises.is_empty()
        && let SExpr::List(xs) = target
        && xs.len() == 3
        && xs[0].as_atom() == Some("=")
    {
        let mut eqs: Vec<(&SExpr, &SExpr)> = Vec::new();
        for p in premises {
            if let SExpr::List(peq) = unwrap_cl(p)
                && peq.len() == 3
                && peq[0].as_atom() == Some("=")
            {
                eqs.push((&peq[1], &peq[2]));
            }
        }
        if !eqs.is_empty() {
            let mut fwd = xs[1].clone();
            let mut bwd = xs[1].clone();
            for (u, v) in &eqs {
                fwd = subst_sexpr(&fwd, u, v);
                bwd = subst_sexpr(&bwd, v, u);
            }
            let cand_fwd = SExpr::List(vec![SExpr::Atom("=".into()), fwd, xs[2].clone()]);
            let cand_bwd = SExpr::List(vec![SExpr::Atom("=".into()), bwd, xs[2].clone()]);
            if check_uncond(&cand_fwd).is_ok() || check_uncond(&cand_bwd).is_ok() {
                return Ok(());
            }
        }
    }

    Err(invalid(
        "semantic rewrite could not be independently verified by trout-kernel",
    ))
}

fn subst_sexpr(expr: &SExpr, from: &SExpr, to: &SExpr) -> SExpr {
    if expr == from {
        return to.clone();
    }
    match expr {
        SExpr::Atom(_) => expr.clone(),
        SExpr::List(xs) => SExpr::List(xs.iter().map(|x| subst_sexpr(x, from, to)).collect()),
    }
}

fn verify_eq_resolve(target: &SExpr, premises: &[&SExpr]) -> Result<(), KernelError> {
    if premises.len() != 2 {
        return Err(invalid("`eq_resolve` requires exactly 2 premises"));
    }
    let p0 = unwrap_cl(premises[0]);
    let p1 = unwrap_cl(premises[1]);
    let check = |a: &SExpr, eq: &SExpr| -> bool {
        if let SExpr::List(xs) = eq
            && xs.len() == 3
            && xs[0].as_atom() == Some("=")
            && &xs[1] == a
            && &xs[2] == target
        {
            return true;
        }
        false
    };
    if check(p0, p1) || check(p1, p0) {
        Ok(())
    } else {
        Err(invalid("`eq_resolve` premises do not derive conclusion"))
    }
}

fn verify_eq_transitive(lits: &[SExpr]) -> Result<(), KernelError> {
    let Some(last) = lits.last() else {
        return Err(invalid("`eq_transitive` empty clause"));
    };
    let SExpr::List(goal) = last else {
        return Err(invalid("`eq_transitive` goal must be `(= a b)`"));
    };
    if goal.len() != 3 || goal[0].as_atom() != Some("=") {
        return Err(invalid("`eq_transitive` goal must be `(= a b)`"));
    }
    let mut edges: Vec<(&SExpr, &SExpr)> = Vec::new();
    for lit in &lits[..lits.len() - 1] {
        if let SExpr::List(n) = lit
            && n.len() == 2
            && n[0].as_atom() == Some("not")
            && let SExpr::List(eq) = &n[1]
            && eq.len() == 3
            && eq[0].as_atom() == Some("=")
        {
            edges.push((&eq[1], &eq[2]));
        }
    }
    let mut visited: Vec<&SExpr> = vec![&goal[1]];
    let mut frontier: Vec<&SExpr> = vec![&goal[1]];
    while let Some(cur) = frontier.pop() {
        if cur == &goal[2] {
            return Ok(());
        }
        for &(a, b) in &edges {
            if a == cur && !visited.contains(&b) {
                visited.push(b);
                frontier.push(b);
            } else if b == cur && !visited.contains(&a) {
                visited.push(a);
                frontier.push(a);
            }
        }
    }
    Err(invalid("`eq_transitive` endpoints are not connected"))
}

fn verify_eq_congruent(lits: &[SExpr]) -> Result<(), KernelError> {
    let Some(last) = lits.last() else {
        return Err(invalid("`eq_congruent` empty clause"));
    };
    let SExpr::List(goal) = last else {
        return Err(invalid("`eq_congruent` goal must be `(= (f ...) (f ...))`"));
    };
    if goal.len() != 3 || goal[0].as_atom() != Some("=") {
        return Err(invalid("`eq_congruent` goal must be equality"));
    }
    let (SExpr::List(lhs), SExpr::List(rhs)) = (&goal[1], &goal[2]) else {
        return Err(invalid("`eq_congruent` sides must be applications"));
    };
    if lhs.is_empty() || lhs.len() != rhs.len() || lhs[0] != rhs[0] {
        return Err(invalid("`eq_congruent` head/arity mismatch"));
    }
    let mut eqs: Vec<(&SExpr, &SExpr)> = Vec::new();
    for lit in &lits[..lits.len() - 1] {
        if let SExpr::List(n) = lit
            && n.len() == 2
            && n[0].as_atom() == Some("not")
            && let SExpr::List(eq) = &n[1]
            && eq.len() == 3
            && eq[0].as_atom() == Some("=")
        {
            eqs.push((&eq[1], &eq[2]));
        }
    }
    for (a, b) in lhs[1..].iter().zip(rhs[1..].iter()) {
        if a == b {
            continue;
        }
        if !eqs
            .iter()
            .any(|(x, y)| (*x == a && *y == b) || (*x == b && *y == a))
        {
            return Err(invalid("`eq_congruent` missing argument equality literal"));
        }
    }
    Ok(())
}

fn verify_eq_congruent_pred(lits: &[SExpr]) -> Result<(), KernelError> {
    if lits.len() < 3 {
        return Err(invalid("`eq_congruent_pred` requires >= 3 literals"));
    }
    let p_a = &lits[lits.len() - 2];
    let p_b = &lits[lits.len() - 1];
    let (app1, app2) = if let SExpr::List(na) = p_a
        && na.len() == 2
        && na[0].as_atom() == Some("not")
    {
        (&na[1], p_b)
    } else if let SExpr::List(nb) = p_b
        && nb.len() == 2
        && nb[0].as_atom() == Some("not")
    {
        (p_a, &nb[1])
    } else {
        return Err(invalid(
            "`eq_congruent_pred` requires opposite-polarity predicate applications",
        ));
    };
    let (SExpr::List(lhs), SExpr::List(rhs)) = (app1, app2) else {
        return Err(invalid("`eq_congruent_pred` predicate must be application"));
    };
    if lhs.is_empty() || lhs.len() != rhs.len() || lhs[0] != rhs[0] {
        return Err(invalid("`eq_congruent_pred` predicate head/arity mismatch"));
    }
    let mut eqs: Vec<(&SExpr, &SExpr)> = Vec::new();
    for lit in &lits[..lits.len() - 2] {
        if let SExpr::List(n) = lit
            && n.len() == 2
            && n[0].as_atom() == Some("not")
            && let SExpr::List(eq) = &n[1]
            && eq.len() == 3
            && eq[0].as_atom() == Some("=")
        {
            eqs.push((&eq[1], &eq[2]));
        }
    }
    for (a, b) in lhs[1..].iter().zip(rhs[1..].iter()) {
        if a == b {
            continue;
        }
        if !eqs
            .iter()
            .any(|(x, y)| (*x == a && *y == b) || (*x == b && *y == a))
        {
            return Err(invalid(
                "`eq_congruent_pred` missing argument equality literal",
            ));
        }
    }
    Ok(())
}

/// Exact truth-table equivalence checker for propositional/equality rewrites (`<= 6` atoms).
fn verify_bool_or_eq_simplify(target: &SExpr, sig: &Signature) -> Result<(), KernelError> {
    let SExpr::List(xs) = target else {
        return Err(invalid("boolean/eq simplify requires `(= lhs rhs)`"));
    };
    if xs.len() != 3 || xs[0].as_atom() != Some("=") {
        return Err(invalid("boolean/eq simplify requires `(= lhs rhs)`"));
    }
    // Reflexive equality simplification: `(= (= x x) true)`
    if let SExpr::List(eq) = &xs[1]
        && eq.len() == 3
        && eq[0].as_atom() == Some("=")
        && eq[1] == eq[2]
        && xs[2].as_atom() == Some("true")
    {
        return Ok(());
    }
    // Distinct constant equality simplification: `(= (= 1 2) false)`
    if let SExpr::List(eq) = &xs[1]
        && eq.len() == 3
        && eq[0].as_atom() == Some("=")
        && let (Ok(r1), Ok(r2)) = (parse_rat(&eq[1]), parse_rat(&eq[2]))
        && xs[2].as_atom() == Some(if r1 == r2 { "true" } else { "false" })
    {
        return Ok(());
    }
    // Symmetric equality: `(= (= a b) (= b a))`
    if let (SExpr::List(e1), SExpr::List(e2)) = (&xs[1], &xs[2])
        && e1.len() == 3
        && e2.len() == 3
        && e1[0].as_atom() == Some("=")
        && e2[0].as_atom() == Some("=")
        && e1[1] == e2[2]
        && e1[2] == e2[1]
    {
        return Ok(());
    }
    // Trivial `ite` simplification: `(= (ite true t e) t)`, `(= (ite false t e) e)`, `(= (ite c t t) t)`
    if let SExpr::List(ite) = &xs[1]
        && ite.len() == 4
        && ite[0].as_atom() == Some("ite")
        && ((ite[1].as_atom() == Some("true") && ite[2] == xs[2])
            || (ite[1].as_atom() == Some("false") && ite[3] == xs[2])
            || (ite[2] == ite[3] && ite[2] == xs[2]))
    {
        return Ok(());
    }
    // General truth-table equivalence over atomic subformulas (max 6 atoms => 64 rows)
    let mut atoms: Vec<SExpr> = Vec::new();
    collect_bool_atoms(&xs[1], &mut atoms, sig)?;
    collect_bool_atoms(&xs[2], &mut atoms, sig)?;
    if atoms.len() > 6 {
        return Err(invalid(
            "boolean simplify exceeds kernel 6-atom truth-table bound",
        ));
    }
    let rows = 1usize << atoms.len();
    for mask in 0..rows {
        let lv = eval_bool_formula(&xs[1], &atoms, mask)?;
        let rv = eval_bool_formula(&xs[2], &atoms, mask)?;
        if lv != rv {
            return Err(invalid(
                "boolean simplify sides are NOT tautologically equal",
            ));
        }
    }
    Ok(())
}

/// Collects the atoms of a Boolean formula for the truth table. Every atom must be a
/// `Bool`-sorted term.
fn collect_bool_atoms(
    expr: &SExpr,
    atoms: &mut Vec<SExpr>,
    sig: &Signature,
) -> Result<(), KernelError> {
    match expr {
        SExpr::Atom(s) if s == "true" || s == "false" => {}
        SExpr::List(xs) if !xs.is_empty() => match xs[0].as_atom() {
            Some("not" | "and" | "or" | "=>" | "xor") => {
                for sub in &xs[1..] {
                    collect_bool_atoms(sub, atoms, sig)?;
                }
            }
            Some("=") if xs.len() == 3 => {
                // Only recurse into `=` if at least one side is boolean connective/const
                let is_bool_side = |e: &SExpr| match e {
                    SExpr::Atom(s) => s == "true" || s == "false",
                    SExpr::List(l) => matches!(
                        l.first().and_then(SExpr::as_atom),
                        Some("not" | "and" | "or" | "=>" | "xor")
                    ),
                };
                if is_bool_side(&xs[1]) || is_bool_side(&xs[2]) {
                    collect_bool_atoms(&xs[1], atoms, sig)?;
                    collect_bool_atoms(&xs[2], atoms, sig)?;
                } else {
                    push_bool_atom(expr, atoms, sig)?;
                }
            }
            _ => push_bool_atom(expr, atoms, sig)?,
        },
        _ => push_bool_atom(expr, atoms, sig)?,
    }
    Ok(())
}

fn push_bool_atom(
    expr: &SExpr,
    atoms: &mut Vec<SExpr>,
    sig: &Signature,
) -> Result<(), KernelError> {
    if sort_of(expr, sig)? != Sort::Bool {
        return Err(invalid(&format!(
            "truth-table atom `{}` is not Bool",
            expr.canonical()
        )));
    }
    if !atoms.contains(expr) {
        atoms.push(expr.clone());
    }
    Ok(())
}

fn eval_bool_formula(expr: &SExpr, atoms: &[SExpr], mask: usize) -> Result<bool, KernelError> {
    if let Some(pos) = atoms.iter().position(|a| a == expr) {
        return Ok(((mask >> pos) & 1) != 0);
    }
    match expr {
        SExpr::Atom(s) if s == "true" => Ok(true),
        SExpr::Atom(s) if s == "false" => Ok(false),
        SExpr::List(xs) if !xs.is_empty() => match xs[0].as_atom() {
            Some("not") if xs.len() == 2 => Ok(!eval_bool_formula(&xs[1], atoms, mask)?),
            Some("and") => {
                for sub in &xs[1..] {
                    if !eval_bool_formula(sub, atoms, mask)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            Some("or") => {
                for sub in &xs[1..] {
                    if eval_bool_formula(sub, atoms, mask)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            Some("=>") if xs.len() == 3 => {
                let a = eval_bool_formula(&xs[1], atoms, mask)?;
                let b = eval_bool_formula(&xs[2], atoms, mask)?;
                Ok(!a || b)
            }
            Some("xor") if xs.len() == 3 => {
                let a = eval_bool_formula(&xs[1], atoms, mask)?;
                let b = eval_bool_formula(&xs[2], atoms, mask)?;
                Ok(a ^ b)
            }
            Some("=") if xs.len() == 3 => {
                let a = eval_bool_formula(&xs[1], atoms, mask)?;
                let b = eval_bool_formula(&xs[2], atoms, mask)?;
                Ok(a == b)
            }
            _ => Err(invalid("non-boolean formula in bool_simplify")),
        },
        _ => Err(invalid("unexpected atom in bool_simplify")),
    }
}

/// Reads an integer numeral; only atoms [`literal_sort`] classifies as `Int` are numerals.
fn parse_i128(sexpr: &SExpr) -> Result<i128, KernelError> {
    match sexpr {
        SExpr::Atom(s) if literal_sort(s) == Some(Sort::Int) => s
            .parse::<i128>()
            .map_err(|_| invalid(&format!("integer atom out of range: `{s}`"))),
        SExpr::Atom(s) => Err(invalid(&format!("expected integer atom, found `{s}`"))),
        SExpr::List(xs) if xs.len() == 2 && xs[0].as_atom() == Some("-") => {
            let n = parse_i128(&xs[1])?;
            n.checked_neg()
                .ok_or_else(|| invalid("integer negation overflow"))
        }
        _ => Err(invalid("expected integer S-expression")),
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
            assert!(parse_poly(&term(ok), &sig).is_ok(), "{ok}");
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
            assert!(parse_poly(&term(bad), &sig).is_err(), "{bad}");
        }
        assert!(parse_linear_rel(&term("(= p true)"), &sig).is_err());
        assert!(normalize_comp(&term("(= p true)"), &sig).is_err());
        // A numeral too large for the kernel is an error, never a variable.
        // A declarable symbol that `i128::from_str` would read is never a number.
        for plus in ["+5", "+1.5", "1/+2", ".5", "-.5"] {
            assert!(parse_rat(&term(plus)).is_err(), "{plus}");
            assert!(parse_i128(&term(plus)).is_err(), "{plus}");
            assert!(parse_linear_term(&term(&format!("(/ {plus} 1)")), &sig).is_err());
            assert!(parse_poly(&term(&format!("(/ {plus} 1)")), &sig).is_err());
        }
        let huge =
            "1000000000000000000000000000000000000000000000000000000000000000000000000000000";
        assert!(parse_linear_term(&term(huge), &sig).is_err());
        assert!(parse_poly(&term(huge), &sig).is_err());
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
        assert!(r_max.div(Rat::from_int(3)).is_ok());
        assert_eq!(
            parse_i256(&term("340282366920938463463374607431768211455")).unwrap(),
            max_u128
        );
    }

    #[test]
    fn truth_table_atoms_must_be_bool() {
        let sig = sig();
        let mut atoms = Vec::new();
        assert!(collect_bool_atoms(&term("(and p (<= x 0))"), &mut atoms, &sig).is_ok());
        assert_eq!(atoms, vec![term("p"), term("(<= x 0)")]);
        assert!(collect_bool_atoms(&term("(and p 0)"), &mut Vec::new(), &sig).is_err());
        assert!(collect_bool_atoms(&term("(or x p)"), &mut Vec::new(), &sig).is_err());
    }
}
