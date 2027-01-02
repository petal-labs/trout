//! The keys lowering (`trout-mir`) gives callables, shared with the duplicate-definition
//! check (`E0319`) so the two can never drift apart: a collision the check misses would let
//! lowering silently keep one definition of two.

use std::collections::{BTreeMap, BTreeSet};
use trout_syntax::ast::{
    FnSig, ImplDecl, ImplMemberKind, Param, SourceFile, SpecMemberKind, TopItemKind, TypeExpr,
    TypeKind,
};

/// Built-in scalar/view type names that may receive inherent or spec `impl` methods.
pub fn is_builtin_receiver_type(name: &str) -> bool {
    matches!(
        name,
        "bool"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "isize"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "usize"
            | "f32"
            | "f64"
            | "Str"
            | "Bytes"
    )
}

/// Resolved owner of a method lowered on a struct, enum, or built-in type.
pub fn impl_struct(imp: &ImplDecl, is_struct: impl Fn(&str) -> bool) -> Option<String> {
    let owner = imp.receiver_key()?;
    is_struct(&owner).then(|| owner.into_owned())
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
        Some(s) if has_receiver(sig) => format!(
            "method.{}.{}",
            crate::pkg::bind::encode_segment(s),
            sig.name
        ),
        _ => sig.name.clone(),
    }
}

/// The path a call names a receiverless impl function by, `<impl path>::name` with `::`
/// separators: lowering's `qualified_fns` key and the verifier's exact callee key for it.
/// A static call names its complete owner.
pub fn static_call_path(imp: &ImplDecl, name: &str) -> String {
    format!("{}::{name}", imp.path.owner_key())
}

/// The report symbol for member `name` of `imp`: `Type::Spec::name` for an impl of a spec
/// for a named type, else `<impl path>::name`. Two impls of one spec for different types
/// are two symbols, so a verdict (or a cached proof) for one never answers for the other.
/// It is a plain name that a release record can list. Paths may themselves contain `::`,
/// so a symbol is never parsed back into its parts (a spec gap carries its spec as a
/// field), and E0319 refuses two members with one symbol. The
/// verifier, the proof cache, the trust audit (and so a release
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

/// What a bare name or a partial path denotes among the receiverless callables
/// ([`CallableNames::resolve`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution<'a> {
    /// The top-level function of that name.
    Free(&'a str),
    /// The receiverless callable with this canonical call path: a spec's declaration
    /// together with the impl of that spec defining it, or an impl's static.
    Path(&'a str),
    /// Several candidates (or a path naming none of the name's candidates): no definition.
    Ambiguous,
    /// No receiverless callable has that name.
    NotCallable,
}

/// The one resolver of bare names and partial paths for receiverless callables, shared by
/// the checker, lowering and the verifier so the three cannot resolve a reference
/// differently.
///
/// A bare callable name selects its module value binding. A qualified path must match an exact
/// spelling of a declaration. Module imports have already been bound in their file.
/// The checker and the verifier index every file, test code included, so a reference that
/// test code makes ambiguous is refused (E0319) and gets no contract. Lowering indexes the
/// build's files, after test code is stripped: it can only see fewer candidates, so it
/// never resolves a reference to a body the verifier resolved differently. A reference the
/// verifier refuses for a test candidate gets no contract and is never proven.
#[derive(Debug, Default, Clone)]
pub struct CallableNames {
    free: BTreeSet<String>,
    exact: BTreeMap<String, Option<String>>,
    members: BTreeSet<String>,
    methods: BTreeSet<String>,
    /// `Spec::name` of receiverless spec functions that several types implement. Each
    /// implementation is then known as `Type::name`, and the spec's own path names none.
    shared: BTreeSet<String>,
    /// Bare name to its distinct receiverless definitions.
    paths: BTreeMap<String, BTreeSet<String>>,
}

impl CallableNames {
    pub fn index<'a>(files: impl IntoIterator<Item = &'a SourceFile>) -> Self {
        let mut names = Self::default();
        let items: Vec<_> = files.into_iter().flat_map(|f| &f.items).collect();
        let mut implemented: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for item in &items {
            let TopItemKind::Impl(imp) = &item.kind else {
                continue;
            };
            for m in &imp.members {
                if let ImplMemberKind::Fn(f) = &m.kind
                    && !has_receiver(&f.sig)
                    && let Some(alias) = type_call_path(imp, &f.sig.name)
                {
                    let path = static_call_path(imp, &f.sig.name);
                    implemented.entry(path).or_default().insert(alias);
                }
            }
        }
        names.shared = implemented
            .into_iter()
            .filter(|(_, types)| types.len() > 1)
            .map(|(path, _)| path)
            .collect();
        for item in items {
            match &item.kind {
                TopItemKind::Fn(f) => {
                    names.free.insert(f.sig.name.clone());
                }
                TopItemKind::ExternBlock(b) => {
                    names.free.extend(b.fns.iter().map(|f| f.name.clone()))
                }
                TopItemKind::Enum(e) => {
                    names
                        .members
                        .extend(e.variants.iter().map(|v| format!("{}::{}", e.name, v.name)));
                }
                TopItemKind::Spec(sp) => {
                    let spec = sp.path.owner_key();
                    for m in &sp.members {
                        if let SpecMemberKind::Const(c) = &m.kind {
                            names.members.insert(format!("{spec}::{}", c.name));
                        }
                        if let SpecMemberKind::FnSig(sig) = &m.kind
                            && !has_receiver(sig)
                        {
                            let path = format!("{spec}::{}", sig.name);
                            if names.shared.contains(&path) {
                                names.exact.insert(path, None);
                            } else {
                                names.add(&sig.name, &path, path.clone());
                            }
                        }
                    }
                }
                TopItemKind::Impl(imp) => {
                    for m in &imp.members {
                        match &m.kind {
                            ImplMemberKind::Const(c) => {
                                names.members.insert(static_call_path(imp, &c.name));
                            }
                            ImplMemberKind::Fn(f) if has_receiver(&f.sig) => {
                                names.methods.insert(static_call_path(imp, &f.sig.name));
                                if let Some(path) = type_call_path(imp, &f.sig.name) {
                                    names.methods.insert(path);
                                }
                            }
                            _ => {}
                        }
                        if let ImplMemberKind::Fn(f) = &m.kind
                            && !has_receiver(&f.sig)
                        {
                            let path = names.static_path(imp, &f.sig.name);
                            names.add(&f.sig.name, &path, path.clone());
                            if let Some(alias) = type_call_path(imp, &f.sig.name) {
                                names.add(&f.sig.name, &path, alias);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        names
    }

    /// The canonical path of a receiverless impl function: lowering's `qualified_fns` key and
    /// the verifier's callee key. This is [`static_call_path`], or `Type::name` when several
    /// types implement the same spec function.
    pub fn static_path(&self, imp: &ImplDecl, name: &str) -> String {
        let path = static_call_path(imp, name);
        if self.shared.contains(&path)
            && let Some(own) = type_call_path(imp, name)
        {
            return own;
        }
        path
    }

    fn add(&mut self, name: &str, path: &str, spelling: String) {
        let candidate = self
            .exact
            .entry(spelling)
            .or_insert_with(|| Some(path.to_owned()));
        if candidate.as_deref() != Some(path) {
            *candidate = None;
        }
        self.paths
            .entry(name.to_owned())
            .or_default()
            .insert(path.to_owned());
    }

    /// Intrinsic namespaces and non-callable declarations have their own type checkers.
    /// A free function or static with the same leaf must not capture such a reference.
    fn non_function_path(&self, reference: &str) -> bool {
        let Some((owner, _)) = reference.rsplit_once("::") else {
            return false;
        };
        self.members.contains(reference)
            || is_builtin_receiver_type(owner)
            || matches!(
                owner,
                "core"
                    | "StackPool"
                    | "TaskPool"
                    | "SlotPool"
                    | "SlicePool"
                    | "ArenaPool"
                    | "SharedPool"
                    | "TaskGraph"
                    | "ReserveErr"
                    | "Box"
                    | "Result"
                    | "Option"
                    | "fmt"
            )
    }

    pub(crate) fn unknown_qualifier(&self, reference: &str) -> bool {
        reference.contains("::")
            && !self.exact.contains_key(reference)
            && !self.methods.contains(reference)
            && !self.non_function_path(reference)
    }

    /// Public singleton statics retain their documented leaf export. Disambiguate
    /// every colliding static by owner, independent of file or declaration order.
    pub fn static_member_linkage(&self, imp: &ImplDecl, name: &str) -> String {
        let path = self.static_path(imp, name);
        let owner = path.strip_suffix(&format!("::{name}")).unwrap_or(&path);
        if !owner.starts_with("pkg__")
            && !self.is_free(name)
            && self.paths.get(name).is_some_and(|paths| paths.len() == 1)
        {
            return name.to_owned();
        }
        format!(
            "static.{}.{}",
            crate::pkg::bind::encode_segment(owner),
            name
        )
    }

    /// Whether a top-level function has this name: no static may then take it as its key.
    pub fn is_free(&self, name: &str) -> bool {
        self.free.contains(name)
    }

    /// Resolves `reference`, a bare name or a `::`-separated path (`.` is read as `::`).
    pub fn resolve(&self, reference: &str) -> Resolution<'_> {
        let reference = reference.replace('.', "::");
        let Some((_, leaf)) = reference.rsplit_once("::") else {
            if let Some(name) = self.free.get(&reference) {
                return Resolution::Free(name);
            }
            return match self.paths.get(&reference) {
                Some(_) => Resolution::Ambiguous,
                None => Resolution::NotCallable,
            };
        };
        match self.exact.get(&reference) {
            Some(Some(path)) => Resolution::Path(path),
            Some(None) => Resolution::Ambiguous,
            None if self.non_function_path(&reference) => Resolution::NotCallable,
            None if self.free.contains(leaf) || self.paths.contains_key(leaf) => {
                Resolution::Ambiguous
            }
            None => Resolution::NotCallable,
        }
    }

    /// The key a map indexed by callable keys (bare names and canonical call paths) holds
    /// `reference` under: its resolution, or for a name no receiverless callable has, the
    /// original reference for other constructs such as methods and externs.
    pub fn key(&self, reference: &str) -> Option<String> {
        match self.resolve(reference) {
            Resolution::Free(k) | Resolution::Path(k) => Some(k.to_owned()),
            Resolution::Ambiguous => None,
            Resolution::NotCallable => Some(reference.to_owned()),
        }
    }
}

/// `Type::name` for a receiverless member of `impl Spec for Type`: a second spelling of
/// its call path `Spec::name`.
pub fn type_call_path(imp: &ImplDecl, name: &str) -> Option<String> {
    match &imp.for_type {
        Some(TypeExpr {
            kind: TypeKind::Named { path, .. },
            ..
        }) => Some(format!("{}::{name}", path.owner_key())),
        _ => None,
    }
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
    }

    #[test]
    fn receiver_and_static_keys_keep_the_complete_owner() {
        let file = parse_source(
            "impl a::S { fn new() -> i64 { 1 } }\nimpl Factory for b::S { fn new() -> i64 { 2 } }",
        )
        .unwrap();
        let [first, second] = file.items.as_slice() else {
            panic!("expected two impls")
        };
        let (TopItemKind::Impl(a), TopItemKind::Impl(b)) = (&first.kind, &second.kind) else {
            panic!("expected two impls")
        };
        assert_eq!(impl_struct(a, |s| s == "a::S").as_deref(), Some("a::S"));
        assert_eq!(impl_struct(b, |s| s == "b::S").as_deref(), Some("b::S"));
        assert!(impl_struct(a, |s| s == "S").is_none());
        assert_eq!(static_call_path(a, "new"), "a::S::new");
        assert_eq!(type_call_path(b, "new").as_deref(), Some("b::S::new"));
    }

    fn names(src: &str) -> CallableNames {
        CallableNames::index([&parse_source(src).unwrap()])
    }

    #[test]
    fn a_free_function_owns_its_bare_name() {
        let n = names(
            "struct T {\n    v: i64,\n}\n\nimpl T {\n    fn f() -> i64 {\n        1\n    }\n}\n\nfn f() -> i64 {\n    2\n}\n",
        );
        assert_eq!(n.resolve("f"), Resolution::Free("f"));
        assert_eq!(n.resolve("T::f"), Resolution::Path("T::f"));
        assert_eq!(n.resolve("api::f"), Resolution::Ambiguous);
        assert!(n.is_free("f"));
    }

    #[test]
    fn a_spec_and_its_impl_are_one_candidate() {
        let n = names(
            "spec pol {\n    fn f() -> i64\n}\n\nstruct S {\n    v: i64,\n}\n\nimpl pol for S {\n    fn f() -> i64 {\n        1\n    }\n}\n",
        );
        assert_eq!(n.resolve("f"), Resolution::Ambiguous);
        for r in ["pol::f", "S::f"] {
            assert_eq!(n.resolve(r), Resolution::Path("pol::f"), "{r}");
        }
        assert_eq!(n.resolve("x::f"), Resolution::Ambiguous);
        assert_eq!(n.resolve("g"), Resolution::NotCallable);
    }

    #[test]
    fn two_candidates_are_ambiguous_in_either_order() {
        let q = "spec q {\n    fn f() -> i64\n}\n\n";
        let pol = "spec pol {\n    fn f() -> i64\n}\n\n";
        for src in [format!("{q}{pol}"), format!("{pol}{q}")] {
            let n = names(&src);
            assert_eq!(n.resolve("f"), Resolution::Ambiguous);
            assert_eq!(n.resolve("pol::f"), Resolution::Path("pol::f"));
            assert_eq!(n.resolve("q::f"), Resolution::Path("q::f"));
        }
    }

    #[test]
    fn qualified_calls_require_exact_owner_paths() {
        let n = names("spec finance.Budget {\n    fn spend() -> i64\n}\n");
        assert_eq!(n.resolve("Budget::spend"), Resolution::Ambiguous);
        assert_eq!(
            n.resolve("finance.Budget::spend"),
            Resolution::Path("finance::Budget::spend")
        );
        assert_eq!(n.resolve("get::spend"), Resolution::Ambiguous);
        let two = names(
            "spec Budget {\n    fn spend() -> i64\n}\n\nspec savings.Budget {\n    fn spend() -> i64\n}\n",
        );
        assert_eq!(
            two.resolve("Budget::spend"),
            Resolution::Path("Budget::spend")
        );
        assert_eq!(
            two.resolve("savings::Budget::spend"),
            Resolution::Path("savings::Budget::spend")
        );
    }
}
