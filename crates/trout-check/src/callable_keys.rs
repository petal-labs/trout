//! The keys lowering (`trout-mir`) gives callables, shared with the duplicate-definition
//! check (`E0319`) so the two can never drift apart: a collision the check misses would let
//! lowering silently keep one definition of two.

use trout_syntax::ast::{FnSig, ImplDecl, Param, TypeExpr, TypeKind};

/// The struct an impl block's receiver methods are lowered on: the last segment of a named
/// `for` type, else the impl path's last segment when `is_struct` says it names a struct.
pub fn impl_struct(imp: &ImplDecl, is_struct: impl Fn(&str) -> bool) -> Option<&str> {
    match &imp.for_type {
        Some(TypeExpr {
            kind: TypeKind::Named { path, .. },
            ..
        }) => Some(path.last_ident()),
        _ => {
            let last = imp.path.last_ident();
            is_struct(last).then_some(last)
        }
    }
}

/// Whether a function takes a receiver (`self`) as its first parameter.
pub fn has_receiver(sig: &FnSig) -> bool {
    sig.params
        .first()
        .is_some_and(|p| matches!(p, Param::Receiver { .. }))
}

/// Lowering's key for an impl member: `Struct__name` for a method with a receiver on a
/// struct ([`impl_struct`]), else the bare name, which top-level and `trusted extern`
/// functions share.
pub fn member_key(struct_name: Option<&str>, sig: &FnSig) -> String {
    match struct_name {
        Some(s) if has_receiver(sig) => format!("{s}__{}", sig.name),
        _ => sig.name.clone(),
    }
}
