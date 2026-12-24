//! The one definition of test code, shared by lowering, the verifier, the checker (`E0318`)
//! and registry acceptance, so what is compiled, what is verified and what is exempt from
//! verification can never drift apart.
//!
//! Test code is every top-level item marked `@test` or `@sim_test` (a test impl included,
//! with all its members) and every impl member marked `@test` or `@sim_test`. Non-test
//! builds strip it ([`strip_test_items`]) and the verifier skips it ([`verifier_skips`]).

use trout_syntax::ast::{Attr, SourceFile, TopItemKind};

/// Whether these attributes mark an item or impl member as test code.
pub fn is_test_attrs(attrs: &[Attr]) -> bool {
    attrs
        .iter()
        .any(|a| a.name == "test" || a.name == "sim_test")
}

/// Whether the verifier skips an item or impl member with these attributes: test code
/// and `@unverified` code. `@unverified` code is still compiled; test code is not.
pub fn verifier_skips(attrs: &[Attr]) -> bool {
    is_test_attrs(attrs) || attrs.iter().any(|a| a.name == "unverified")
}

/// `files` without test code, for non-test builds: a non-test reference to a test item
/// then fails to resolve instead of running unverified code.
pub fn strip_test_items(files: &[SourceFile]) -> Vec<SourceFile> {
    files
        .iter()
        .map(|file| {
            let mut file = file.clone();
            // A spec is never stripped: it is a contract, and the spec lock covers it.
            file.items.retain(|item| {
                matches!(item.kind, TopItemKind::Spec(_)) || !is_test_attrs(&item.attrs)
            });
            for item in &mut file.items {
                if let TopItemKind::Impl(imp) = &mut item.kind {
                    imp.members.retain(|m| !is_test_attrs(&m.attrs));
                }
            }
            file
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use trout_syntax::ast::ImplMemberKind;
    use trout_syntax::parse_source;

    #[test]
    fn strips_test_items_and_test_members_only() {
        let file = parse_source(
            "struct S {\n    v: i64,\n}\n\n@test\nfn t() -> i64 {\n    1\n}\n\n\
             @sim_test\nimpl S {\n    fn probe(self) -> i64 {\n        self.v\n    }\n}\n\n\
             impl S {\n    fn get(self) -> i64 {\n        self.v\n    }\n\n    \
             @test\n    fn peek(self) -> i64 {\n        self.v\n    }\n}\n\n\
             pub fn f() -> i64 {\n    2\n}\n",
        )
        .unwrap();
        let stripped = strip_test_items(&[file]);
        let mut names = Vec::new();
        for item in &stripped[0].items {
            match &item.kind {
                TopItemKind::Fn(d) => names.push(d.sig.name.clone()),
                TopItemKind::Impl(imp) => {
                    for m in &imp.members {
                        if let ImplMemberKind::Fn(d) = &m.kind {
                            names.push(format!("S::{}", d.sig.name));
                        }
                    }
                }
                _ => {}
            }
        }
        assert_eq!(names, vec!["S::get".to_string(), "f".to_string()]);
    }
}
