//! A recursive function can rely on its own contract only if `dec` shows that it ends.
use std::collections::BTreeMap;
use trout_check::VerifierPolicy;
use trout_syntax::parse_source;
use trout_verify::{VerificationReport, verify_workspace};

fn reports(source: &str) -> BTreeMap<String, VerificationReport> {
    verify_workspace(
        &[parse_source(source).unwrap()],
        &[],
        &VerifierPolicy::default(),
    )
    .into_iter()
    .map(|r| (r.symbol.clone(), r))
    .collect()
}

fn expect(source: &str, proven: &[&str], rejected: &[&str]) {
    let reports = reports(source);
    for name in proven {
        let r = &reports[*name];
        assert!(r.overall.is_proven(), "{r:?}");
    }
    for name in rejected {
        let r = &reports[*name];
        assert!(!r.overall.is_proven(), "{r:?}");
    }
}

/// The measure can be an argument, a length or a field.
#[test]
fn a_smaller_measure_proves_recursion() {
    expect(
        r#"
fn fact(n: i64) -> i64
  req n >= 0
  req n <= 10
  ens ret >= 0
  dec n
{
    if n == 0 {
        0
    } else {
        fact(n - 1)
    }
}

fn even(n: i64) -> i64
  req n >= 0
  ens ret >= 0
  ens ret <= 1
  dec n
{
    if n == 0 {
        1
    } else {
        odd(n - 1)
    }
}

fn odd(n: i64) -> i64
  req n >= 0
  ens ret >= 0
  ens ret <= 1
  dec n
{
    if n == 0 {
        0
    } else {
        even(n - 1)
    }
}

fn sum(xs: Slice[i64], at: i64) -> i64
  req at >= 0
  req at <= xs.len
  ens ret >= 0
  dec xs.len - at
{
    if at == xs.len {
        0
    } else {
        sum(xs, at + 1)
    }
}

fn only_dec_ok(n: i64)
  dec n
{
    if n > 0 {
        only_dec_ok(n - 1)
    }
}

struct Node {
    at: i64,
}

impl Node {
    fn down(self, n: i64) -> i64
      req n >= 0
      ens ret == 0
      dec n
    {
        if n == 0 {
            0
        } else {
            self.down(n - 1)
        }
    }

    fn walk(mut self) -> i64
      req self.at >= 0
      ens ret == 0
      dec self.at
    {
        if self.at == 0 {
            0
        } else {
            self.at -= 1
            self.walk()
        }
    }

    fn stuck(mut self) -> i64
      req self.at >= 0
      ens ret == 0
      dec self.at
    {
        self.stuck()
    }
}

fn arg(c: Node) -> i64
  req c.at >= 0
  ens ret == 0
  dec c.at
{
    if c.at == 0 {
        0
    } else {
        let d = Node { at: c.at - 1 }
        arg(d)
    }
}
"#,
        &[
            "fact",
            "even",
            "odd",
            "sum",
            "only_dec_ok",
            "Node::down",
            "Node::walk",
            "arg",
        ],
        &["Node::stuck"],
    );
}

#[test]
fn a_measure_has_to_get_smaller_and_stay_positive() {
    expect(
        r#"
fn no_base(n: i64) -> i64
  req n >= 0
  ens ret >= 0
  dec n
{
    no_base(n - 1)
}

fn grows(n: i64) -> i64
  req n >= 0
  req n <= 10
  ens ret >= 0
  dec n
{
    if n == 0 {
        0
    } else {
        grows(n)
    }
}

fn only_dec(n: i64)
  dec n
{
    only_dec(n)
}
"#,
        &[],
        &["no_base", "grows", "only_dec"],
    );
}

/// Calls in a cycle, in a condition and with an unused result.
#[test]
fn recursion_without_a_measure_proves_nothing() {
    expect(
        r#"
fn f(n: i64) -> i64
  ens ret >= 5
{
    f(n)
}

fn g(n: i64) -> i64
  ens ret >= 5
{
    h(n)
}

fn h(n: i64) -> i64
  ens ret >= 5
{
    g(n)
}

fn is_zero(n: i64) -> bool
  ens ret == (n == 0)
{
    is_zero(n)
}

fn discards(n: i64) -> i64
  ens ret == 5
{
    let _ = discards(n)
    5
}

fn to_plain(n: i64) -> i64
  req n >= 0
  ens ret == 7
  dec n
{
    plain(n)
}

fn plain(n: i64) -> i64 {
    to_plain(n)
}
"#,
        &[],
        &["f", "g", "h", "is_zero", "discards", "to_plain"],
    );
}

#[test]
fn passing_a_function_on_counts_as_calling_it() {
    expect(
        r#"
fn apply(f: fn(i64) -> i64, n: i64) -> i64 {
    f(n)
}

fn by_value(n: i64) -> i64
  ens ret == 5
{
    apply(by_value, n)
}

fn by_closure(n: i64) -> i64
  ens ret == 5
{
    let g = |m| by_closure(m)
    let y: i64 = g(n)
    5
}

fn passes(n: i64) -> i64
  ens ret == 5
{
    helper(n)
}

fn helper(n: i64) -> i64
  ens ret == 5
{
    apply(passes, n)
}

fn by_unused_value(n: i64) -> i64
  ens ret == 5
{
    let _ = apply(by_unused_value, n)
    5
}
"#,
        &[],
        &[
            "by_value",
            "by_closure",
            "passes",
            "helper",
            "by_unused_value",
        ],
    );
}

#[test]
fn recursion_can_pass_through_a_spec() {
    expect(
        r#"
spec Make {
    fn make(n: i64) -> i64
      req n >= 0
      ens ret == 1
      dec n

    fn size(self, n: i64) -> i64
      req n >= 0
      ens ret == 1
      dec n
}

spec Loose {
    fn go(self, n: i64) -> i64
      ens ret == 1
}

struct A {
    at: i64,
}

impl Make for A {
    fn make(n: i64) -> i64 {
        if n == 0 {
            1
        } else {
            again[A](n - 1)
        }
    }

    fn size(self, n: i64) -> i64 {
        let x: i64 = again[A](n)
        1
    }
}

impl Loose for A {
    fn go(self, n: i64) -> i64 {
        bounce(self, n)
    }
}

fn again[T: Make](n: i64) -> i64
  req n >= 0
  ens ret == 1
  dec n + 1
{
    T::make(n)
}

fn bounce(a: A, n: i64) -> i64
  ens ret == 1
{
    a.go(n)
}

fn through(c: Box[dyn Loose], n: i64) -> i64
  ens ret == 1
{
    c.go(n)
}
"#,
        &["again", "A::Make::size", "through"],
        &["A::Make::make", "A::Loose::go", "bounce"],
    );
}

#[test]
fn a_local_with_the_name_of_its_function_is_not_recursion() {
    expect(
        r#"
fn shadow(shadow: i64) -> i64
  req shadow >= 0
  ens ret >= 0
{
    shadow
}

fn total(n: i64) -> i64
  req n >= 0
  ens ret >= 0
{
    let total = n
    total
}

fn free(n: i64) -> i64 {
    if n == 0 {
        0
    } else {
        free(n - 1)
    }
}
"#,
        &["shadow", "total", "free"],
        &[],
    );
}

#[test]
fn assignments_in_closures_and_match_arms_count() {
    expect(
        r#"
fn captured() -> i64
  ens ret == 0
{
    let z = 1 as i64
    let mut n: i64 = 0
    let g = |x| { n = x
      x }
    let y: i64 = g(5)
    n
}

fn in_an_arm(n: i64) -> i64
  req n >= 0
  req n <= 100
  ens ret == 0
{
    let mut x: i64 = 0
    for i in 0..n {
        match i {
            3 => {
                x = 1
            }
            _ => {}
        }
    }
    x
}
"#,
        &[],
        &["captured", "in_an_arm"],
    );
}

#[test]
fn the_report_says_which_function_needs_a_measure() {
    let source = "fn f(n: i64) -> i64\n  ens ret >= 5\n{\n    f(n)\n}\n";
    let r = &reports(source)["f"];
    let [ob] = &r.obligations[..] else {
        panic!("{r:?}");
    };
    assert_eq!(ob.kind, "missing_measure");
    assert!(
        ob.message.contains("`f` needs a `dec` clause"),
        "{}",
        ob.message
    );
    assert_eq!(&source[ob.span.start..ob.span.end], "f(n)");
}

#[test]
fn a_function_has_one_measure() {
    let source = "fn f(n: i64) -> i64\n  req n >= 0\n  ens ret == 0\n  dec n\n  dec n\n{\n    if n == 0 {\n        0\n    } else {\n        f(n - 1)\n    }\n}\n";
    let r = &reports(source)["f"];
    assert!(!r.overall.is_proven(), "{r:?}");
    assert!(
        r.obligations[0].message.contains("only one `dec` clause"),
        "{r:?}"
    );
}
