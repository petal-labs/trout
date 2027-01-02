//! A caller can rely on the contract of a method it calls, and only on the contract when the
//! method that runs is not known (#387).
use std::collections::BTreeMap;
use trout_check::VerifierPolicy;
use trout_kernel::ProofStatus;
use trout_syntax::parse_source;
use trout_verify::verify_workspace;

fn verdicts(source: &str) -> BTreeMap<String, &'static str> {
    verify_workspace(
        &[parse_source(source).unwrap()],
        &[],
        &VerifierPolicy::default(),
    )
    .into_iter()
    .map(|r| {
        let verdict = match r.overall {
            ProofStatus::Proven { .. } => "proven",
            ProofStatus::Refuted { .. } => "refuted",
            ProofStatus::Unknown { .. } => "unknown",
        };
        (r.symbol, verdict)
    })
    .collect()
}

fn expect(source: &str, proven: &[&str], rejected: &[&str]) {
    let verdicts = verdicts(source);
    for name in proven {
        assert_eq!(verdicts[*name], "proven", "{name}: {verdicts:?}");
    }
    for name in rejected {
        assert_ne!(verdicts[*name], "proven", "{name}: {verdicts:?}");
    }
}

#[test]
fn a_method_contract_holds_at_its_call() {
    expect(
        r#"
struct Floor {
    low: i64,
}

impl Floor {
    fn run(self, n: i64) -> i64
      ens ret >= 0
    {
        if n < 0 {
            0
        } else {
            n
        }
    }
}

fn call(c: Floor, n: i64) -> i64
  ens ret >= 0
{
    c.run(n)
}

fn bound(c: Floor, n: i64) -> i64
  ens ret >= 0
{
    let x = c.run(n)
    x
}

fn wrong(c: Floor, n: i64) -> i64
  ens ret >= 1
{
    c.run(n)
}

"#,
        &["Floor::run", "call", "bound"],
        &["wrong"],
    );
}

/// The caller sees the fields that `mut self` leaves behind, and no more than that.
#[test]
fn a_mutable_receiver_has_its_new_fields() {
    expect(
        r#"
struct Counter {
    at: i64,
}

impl Counter {
    fn step(mut self, by: i64) -> i64
      req by >= 1
      req by <= 10
      req self.at >= 0
      req self.at < 1000
      ens self.at > old(self.at)
      ens self.at <= old(self.at) + 10
      ens ret == self.at
    {
        if by > 5 {
            self.at += 5
        } else {
            self.at += by
        }
        self.at
    }

    fn twice(mut self) -> i64
      req self.at >= 0
      req self.at < 500
      ens self.at >= old(self.at) + 2
    {
        self.step(3)
        self.step(4)
    }

    fn twice_wrong(mut self) -> i64
      req self.at >= 0
      req self.at < 500
      ens self.at >= old(self.at) + 30
    {
        self.step(3)
        self.step(4)
    }
}

fn outside(c: Counter) -> i64
  req c.at == 7
  ens ret >= 9
{
    let mut d = Counter { at: c.at }
    let a = d.twice()
    d.at
}

fn outside_wrong(c: Counter) -> i64
  req c.at == 7
  ens ret == 7
{
    let mut d = Counter { at: c.at }
    let a = d.twice()
    d.at
}
"#,
        &["Counter::step", "Counter::twice", "outside"],
        &["Counter::twice_wrong", "outside_wrong"],
    );
}

/// A type parameter and `dyn` have the contract that the spec declares.
#[test]
fn a_spec_contract_holds_for_every_implementation() {
    expect(
        r#"
pub spec Cost {
    fn make(n: i64) -> i64
      req n >= 1
      ens ret >= n

    fn price(self, n: i64) -> i64
      req n > 3
      ens ret >= 0
      ens ret <= 50

    fn grow(mut self, by: i64) -> i64
      req by >= 0
      req by < 10
      ens ret >= by
      ens ret < 1000
}

pub struct Flat {
    low: i64,
}

impl Cost for Flat {
    pub fn make(n: i64) -> i64 {
        n
    }

    pub fn price(self, n: i64) -> i64 {
        if n > 50 {
            50
        } else {
            n
        }
    }

    pub fn grow(mut self, by: i64) -> i64 {
        self.low = by
        by
    }
}

fn concrete(c: Flat) -> i64
  ens ret >= 0
  ens ret <= 50
{
    c.price(4)
}

fn bounded[C: Cost](c: C) -> i64
  ens ret >= 0
  ens ret <= 100
{
    let a = c.price(4)
    let b = c.price(5)
    a + b
}

fn bounded_req[C: Cost](c: C) -> i64
  ens ret >= 0
{
    c.price(2)
}

fn bounded_wrong[C: Cost](c: C) -> i64
  ens ret >= 1
{
    c.price(4)
}

fn object(c: Box[dyn Cost]) -> i64
  ens ret >= 0
  ens ret <= 50
{
    c.price(4)
}

fn object_wrong(c: Box[dyn Cost]) -> i64
  ens ret <= 49
{
    c.price(4)
}

fn object_req(c: Box[dyn Cost]) -> i64 {
    c.price(1)
}

fn object_plain(c: Box[dyn Cost]) -> i64 {
    c.price(7)
}

fn maker[C: Cost](n: i64) -> i64
  req n >= 1
  ens ret >= n
{
    C::make(n)
}

fn maker_req[C: Cost](n: i64) -> i64
  ens ret >= n
{
    C::make(n)
}

fn growing(n: i64) -> i64
  ens ret >= 5
{
    let mut f = Flat { low: 1 }
    let a = f.grow(5)
    a
}

fn through(c: Flat) -> i64
  ens ret >= 0
{
    bounded(c)
}
"#,
        &[
            "concrete",
            "bounded",
            "object",
            "object_plain",
            "maker",
            "growing",
            "through",
        ],
        &[
            "bounded_req",
            "bounded_wrong",
            "object_req",
            "object_wrong",
            "maker_req",
        ],
    );
}

/// Without a proof of every implementation the contract is only a claim.
#[test]
fn an_unverified_implementation_leaves_the_contract_open() {
    expect(
        r#"
pub spec Cost {
    fn price(self, n: i64) -> i64
      ens ret <= 50
}

pub struct Flat {
    low: i64,
}

impl Cost for Flat {
    @unverified
    pub fn price(self, n: i64) -> i64 {
        60
    }
}

fn object(c: Box[dyn Cost]) -> i64
  ens ret <= 50
{
    c.price(4)
}

fn bounded[C: Cost](c: C) -> i64
  ens ret <= 50
{
    c.price(4)
}
"#,
        &[],
        &["object", "bounded"],
    );
}

/// When nothing is known about an expression, the report says which one and where.
#[test]
fn an_unsupported_expression_is_named() {
    let source = "fn f(words: Slice[i64]) -> Option[i64]\n  ens true\n{\n    Some(words[1])\n}\n";
    let [report] = &verify_workspace(
        &[parse_source(source).unwrap()],
        &[],
        &VerifierPolicy::default(),
    )[..] else {
        panic!("one report");
    };
    let [ob] = &report.obligations[..] else {
        panic!("{report:?}");
    };
    assert!(ob.message.contains("`Some(words[1])`"), "{}", ob.message);
    assert_eq!(&source[ob.span.start..ob.span.end], "Some(words[1])");
}
