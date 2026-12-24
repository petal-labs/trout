//! The keys lowering (`trout-mir`) gives callables, shared with the duplicate-definition
//! check (`E0319`) so the two can never drift apart: a collision the check misses would let
//! lowering silently keep one definition of two.

use trout_syntax::ast::{FnSig, ImplDecl, Param, TypeExpr, TypeKind};

/// The struct an impl block's receiver methods are lowered on: the last segment of the
/// impl's receiver type (its `for` type, else its path) when `is_struct` says it names a
/// struct.
pub fn impl_struct(imp: &ImplDecl, is_struct: impl Fn(&str) -> bool) -> Option<String> {
    match imp.receiver_type().kind {
        TypeKind::Named { path, .. } if is_struct(path.last_ident()) => {
            Some(path.last_ident().to_owned())
        }
        _ => None,
    }
}

/// Whether a function takes a receiver (`self`) as its first parameter.
pub fn has_receiver(sig: &FnSig) -> bool {
    sig.params
        .first()
        .is_some_and(|p| matches!(p, Param::Receiver { .. }))
}

/// Lowering's key for an impl member with a receiver: `Struct__name` on a struct
/// ([`impl_struct`]), else the bare name, which top-level functions share. (A receiverless
/// member is lowered under a unique key and called by [`static_call_path`].)
pub fn member_key(struct_name: Option<&str>, sig: &FnSig) -> String {
    match struct_name {
        Some(s) if has_receiver(sig) => format!("{s}__{}", sig.name),
        _ => sig.name.clone(),
    }
}

/// The path a call names a receiverless impl function by, `<impl path>::name` with `::`
/// separators: lowering's `qualified_fns` key and the verifier's exact callee key for it.
/// Each such path names one definition; the bare name is only a fallback.
pub fn static_call_path(imp: &ImplDecl, name: &str) -> String {
    format!("{}::{name}", imp.path.display_str().replace('.', "::"))
}

/// The report symbol for member `name` of `imp`: `Type::Spec::name` for an impl of a spec
/// for a named type, else `<impl path>::name`. Two impls of one spec for different types
/// are two symbols, so a verdict (or a cached proof) for one never answers for the other.
/// Type and spec paths are written with `.`, never `::`, so the form with two `::` is only
/// ever a spec impl's member, and it is a plain name that a release record can list. The
/// verifier, the proof cache, the bundle checker, the trust audit (and so a release
/// record's `unverified`) and acceptance all name impl members through this function.
/// Calls are resolved separately: a named call `Spec::name` gets the spec's contract.
pub fn member_symbol(imp: &ImplDecl, name: &str) -> String {
    let spec = imp.path.display_str();
    match &imp.for_type {
        Some(TypeExpr {
            kind: TypeKind::Named { path, .. },
            ..
        }) => format!("{}::{spec}::{name}", path.display_str()),
        _ => format!("{spec}::{name}"),
    }
}

/// The spec (or impl path) part of a [`member_symbol`] or of `<spec>::<name>`.
pub fn symbol_spec(symbol: &str) -> Option<&str> {
    let (owner, _) = symbol.rsplit_once("::")?;
    Some(owner.split_once("::").map_or(owner, |(_, spec)| spec))
}

#[cfg(test)]
mod tests {
    use super::*;
    use trout_syntax::ast::TopItemKind;
    use trout_syntax::parse_source;

    #[test]
    fn member_symbols_name_the_implementing_type() {
        let file = parse_source(
            "struct A {\n    v: i64,\n}\n\nimpl Scorer for A {\n    fn score(self) -> i64 {\n        1\n    }\n}\n\n\
             impl A {\n    fn get(self) -> i64 {\n        1\n    }\n}\n",
        )
        .unwrap();
        let symbols: Vec<String> = file
            .items
            .iter()
            .filter_map(|i| match &i.kind {
                TopItemKind::Impl(imp) => Some(member_symbol(imp, "m")),
                _ => None,
            })
            .collect();
        assert_eq!(symbols, vec!["A::Scorer::m", "A::m"]);
        assert_eq!(symbol_spec("A::Scorer::m"), Some("Scorer"));
        assert_eq!(symbol_spec("pkg__a__A::x.y::m"), Some("x.y"));
        assert_eq!(symbol_spec("math.prefix::f"), Some("math.prefix"));
        assert_eq!(symbol_spec("f"), None);
    }
}
