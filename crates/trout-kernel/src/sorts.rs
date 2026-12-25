//! Sorts and the well-sortedness pass of the Alethe checker.
//!
//! A certificate carries no declarations, so the caller supplies the obligation's
//! [`Signature`]. Before any proof rule runs, every `assume` formula, every `step` clause
//! and every `:args` term is checked here: each clause literal must be `Bool`, and every
//! application must match the sorts of its operator. Rule checkers may then rely on it: a
//! Boolean rule only sees Boolean formulas, and arithmetic only sees `Int`/`Real` terms.
//!
//! Sort rules (SMT-LIB core and arithmetic, as cvc5 prints them):
//! - `true`, `false`: `Bool`. Numerals `n` / `-n`: `Int`. Decimals `n.m` and rationals `n/d`
//!   (optionally `-`-prefixed): `Real`. Any other atom must be a declared constant.
//! - `not`: one `Bool`. `and`, `or`, `xor`, `=>`: two or more `Bool`s. All give `Bool`.
//! - `=`: two arguments of one sort, giving `Bool`. `ite`: a `Bool` and two branches of one
//!   sort, giving that sort.
//! - `<=`, `<`, `>=`, `>`: two numeric (`Int` or `Real`) arguments, giving `Bool`.
//! - `+`, `*` (two or more), `-` (one or more): numeric arguments, giving `Real` if any
//!   argument is `Real`, else `Int`. `/` (two or more): numeric, giving `Real`.
//!   `to_real`: numeric to `Real`; `to_int`: numeric to `Int`; `is_int`: numeric to `Bool`.
//!   Mixing `Int` and `Real` inside arithmetic is allowed: every arithmetic rule of the
//!   kernel reasons over the rationals, which contain the integers.
//! - A declared function applies to exactly its declared argument sorts.
//! - Nothing else is a term: `let`, `choice`, `!`, binders, undeclared or skolem symbols.

use crate::alethe::{KernelError, SExpr};
use crate::verdict::UnknownReason;
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Sort {
    Bool,
    Int,
    Real,
    /// A sort introduced by `(declare-sort <name> 0)`.
    Uninterpreted(String),
}

impl Sort {
    fn is_numeric(&self) -> bool {
        matches!(self, Self::Int | Self::Real)
    }
}

/// The argument and result sorts of a declared function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunSort {
    pub args: Vec<Sort>,
    pub ret: Sort,
}

/// The constants and functions a certificate may mention, with their sorts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Signature {
    pub consts: BTreeMap<String, Sort>,
    pub funs: BTreeMap<String, FunSort>,
}

/// The operators [`application_sort`] interprets. `in_range` is the kernel's interval
/// predicate `(in_range lo hi min max)` of `bounds_elim`, which matches it by name, so it is
/// built in like the SMT-LIB operators and no signature may declare it.
const OPERATORS: &[&str] = &[
    "not", "and", "or", "xor", "=>", "=", "ite", "<=", "<", ">=", ">", "+", "-", "*", "/",
    "to_real", "to_int", "is_int", "in_range",
];

/// Literals and syntax that are never declarable symbols (besides [`OPERATORS`]).
const RESERVED: &[&str] = &[
    "true", "false", "cl", "!", "let", "choice", "forall", "exists", "lambda",
];

/// Whether `name` may be declared: a plain SMT-LIB simple symbol, which the tokenizer emits
/// as one atom, that starts with a letter or one of `~!@$%^&*_=<>?/`. A name starting with a
/// digit, `+`, `-` or `.` could be read as a number, and `:` starts a keyword, so neither is
/// declarable; quoted `|…|` symbols are not supported.
fn is_declarable(name: &str) -> bool {
    const PUNCT: &str = "~!@$%^&*_-+=<>.?/";
    let symbol_char = |c: char| c.is_ascii_alphanumeric() || PUNCT.contains(c);
    match name.chars().next() {
        Some(first) => {
            (first.is_ascii_alphabetic() || "~!@$%^&*_=<>?/".contains(first))
                && name.chars().all(symbol_char)
        }
        None => false,
    }
}

/// Rejects a signature that declares a name that is not a plain symbol (see
/// [`is_declarable`]), redeclares a built-in, declares a name twice, or declares a nullary
/// function.
pub(crate) fn check_signature(sig: &Signature) -> Result<(), KernelError> {
    let names = sig.consts.keys().chain(sig.funs.keys());
    for name in names {
        if !is_declarable(name) {
            return Err(sort_error(&format!(
                "signature declares `{name}`, which is not a plain symbol"
            )));
        }
        if OPERATORS.contains(&name.as_str())
            || RESERVED.contains(&name.as_str())
            || literal_sort(name).is_some()
        {
            return Err(sort_error(&format!(
                "signature declares `{name}`, which is a built-in"
            )));
        }
    }
    for (name, fun) in &sig.funs {
        if sig.consts.contains_key(name) {
            return Err(sort_error(&format!(
                "signature declares `{name}` both as a constant and as a function"
            )));
        }
        if fun.args.is_empty() {
            return Err(sort_error(&format!(
                "signature declares function `{name}` without arguments"
            )));
        }
    }
    Ok(())
}

/// The sort of a numeral, decimal or rational literal, or `None` if `s` is not one.
pub(crate) fn literal_sort(s: &str) -> Option<Sort> {
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    let magnitude = s.strip_prefix('-').unwrap_or(s);
    if digits(magnitude) {
        return Some(Sort::Int);
    }
    match magnitude.split_once(['.', '/']) {
        Some((a, b)) if digits(a) && digits(b) => Some(Sort::Real),
        _ => None,
    }
}

/// Requires every literal of `clause` (an `assume` formula or a `step` clause) to be a
/// well-sorted `Bool` term.
pub(crate) fn check_clause_sorts(clause: &SExpr, sig: &Signature) -> Result<(), KernelError> {
    for lit in crate::alethe::clause_literals(clause) {
        let sort = sort_of(&lit, sig)?;
        if sort != Sort::Bool {
            return Err(ill_sorted(
                &lit,
                &format!("a clause literal must be Bool, not {sort:?}"),
            ));
        }
    }
    Ok(())
}

/// Requires a step's `:args` entry to be a well-sorted term of any sort, or a string
/// literal (cvc5 names rewrite rules with one; no rule checker reads it).
pub(crate) fn check_arg_sorts(arg: &SExpr, sig: &Signature) -> Result<(), KernelError> {
    if let SExpr::Atom(s) = arg
        && s.len() >= 2
        && s.starts_with('"')
        && s.ends_with('"')
    {
        return Ok(());
    }
    sort_of(arg, sig).map(|_| ())
}

/// Requires `term` to be a well-sorted `Int` or `Real` term.
pub(crate) fn require_numeric(term: &SExpr, sig: &Signature) -> Result<(), KernelError> {
    let sort = sort_of(term, sig)?;
    if sort.is_numeric() {
        Ok(())
    } else {
        Err(ill_sorted(
            term,
            &format!("arithmetic needs an Int or Real term, not {sort:?}"),
        ))
    }
}

/// The sort of a well-sorted term; an error naming the first ill-sorted subterm otherwise.
pub(crate) fn sort_of(term: &SExpr, sig: &Signature) -> Result<Sort, KernelError> {
    match term {
        SExpr::Atom(s) => match s.as_str() {
            "true" | "false" => Ok(Sort::Bool),
            _ => literal_sort(s)
                .or_else(|| sig.consts.get(s).cloned())
                .ok_or_else(|| ill_sorted(term, "undeclared symbol")),
        },
        SExpr::List(items) => {
            let Some((SExpr::Atom(head), args)) = items.split_first() else {
                return Err(ill_sorted(term, "not a function application"));
            };
            if !OPERATORS.contains(&head.as_str()) && !sig.funs.contains_key(head) {
                return Err(ill_sorted(term, "unknown operator or undeclared function"));
            }
            let mut arg_sorts = Vec::with_capacity(args.len());
            for arg in args {
                arg_sorts.push(sort_of(arg, sig)?);
            }
            application_sort(head, &arg_sorts, sig)
                .ok_or_else(|| ill_sorted(term, "operator does not accept these argument sorts"))
        }
    }
}

fn application_sort(head: &str, args: &[Sort], sig: &Signature) -> Option<Sort> {
    let all = |sort: Sort| args.iter().all(|a| *a == sort);
    let numeric = args.iter().all(Sort::is_numeric);
    let arith = if args.contains(&Sort::Real) {
        Sort::Real
    } else {
        Sort::Int
    };
    let n = args.len();
    match head {
        "not" if n == 1 && all(Sort::Bool) => Some(Sort::Bool),
        "and" | "or" | "xor" | "=>" if n >= 2 && all(Sort::Bool) => Some(Sort::Bool),
        "=" if n == 2 && args[0] == args[1] => Some(Sort::Bool),
        "ite" if n == 3 && args[0] == Sort::Bool && args[1] == args[2] => Some(args[1].clone()),
        "<=" | "<" | ">=" | ">" if n == 2 && numeric => Some(Sort::Bool),
        "+" | "*" if n >= 2 && numeric => Some(arith),
        "-" if n >= 1 && numeric => Some(arith),
        "/" if n >= 2 && numeric => Some(Sort::Real),
        "to_real" if n == 1 && numeric => Some(Sort::Real),
        "to_int" if n == 1 && numeric => Some(Sort::Int),
        "is_int" if n == 1 && numeric => Some(Sort::Bool),
        "in_range" if n == 4 && all(Sort::Int) => Some(Sort::Bool),
        _ if OPERATORS.contains(&head) => None,
        _ => sig
            .funs
            .get(head)
            .filter(|f| f.args == args)
            .map(|f| f.ret.clone()),
    }
}

fn ill_sorted(term: &SExpr, why: &str) -> KernelError {
    sort_error(&format!("ill-sorted term `{}`: {why}", term.canonical()))
}

fn sort_error(message: &str) -> KernelError {
    KernelError {
        reason: UnknownReason::CertificateInvalid,
        message: message.to_string(),
    }
}
