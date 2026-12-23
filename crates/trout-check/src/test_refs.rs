//! Keep test code out of non-test code (`E0318`): code outside `@test` / `@sim_test` items
//! may not call or name an `@test` / `@sim_test` function or a member of a test impl. Test
//! code is not verified, so a reference from non-test code would run unverified code.
//!
//! The check runs on the linked workspace, where every cross-package reference has been
//! rewritten to the target's resolved (package-qualified) name, so names compare exactly.
//! Method calls are resolved by member name, as the checker resolves them elsewhere: a
//! method call whose name is a test member's in the caller's own package is refused. Test
//! members of other packages are reachable only through `pub` items and exact paths.

use crate::checker::CheckDiagnostic;
use std::collections::BTreeSet;
use trout_syntax::{ast::*, visit};

/// Test functions and test impl members, by the names non-test code could use for them.
#[derive(Default)]
struct TestItems {
    /// Top-level `@test` / `@sim_test` functions.
    fns: BTreeSet<String>,
    /// `<impl path>::<member>` for members of test impls and test members.
    paths: BTreeSet<String>,
    /// `(package, member name)` of those members, for method calls; `None` is the root.
    methods: BTreeSet<(Option<String>, String)>,
}

fn is_test(attrs: &[Attr]) -> bool {
    attrs
        .iter()
        .any(|a| a.name == "test" || a.name == "sim_test")
}

fn member_name(m: &ImplMember) -> Option<&str> {
    match &m.kind {
        ImplMemberKind::Fn(d) | ImplMemberKind::GhostFn(d) => Some(&d.sig.name),
        ImplMemberKind::Const(c) => Some(&c.name),
        ImplMemberKind::Import(_) => None,
    }
}

fn collect(files: &[SourceFile]) -> TestItems {
    let mut items = TestItems::default();
    for file in files {
        for item in &file.items {
            let item_test = is_test(&item.attrs);
            match &item.kind {
                TopItemKind::Fn(d) | TopItemKind::GhostFn(d) if item_test => {
                    items.fns.insert(d.sig.name.clone());
                }
                TopItemKind::Impl(imp) => {
                    let path = imp.path.display_str();
                    for m in &imp.members {
                        if !(item_test || is_test(&m.attrs)) {
                            continue;
                        }
                        if let Some(name) = member_name(m) {
                            items.paths.insert(format!("{path}::{name}"));
                            items
                                .methods
                                .insert((file.package_id.clone(), name.to_string()));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    items
}

/// Reports every reference from non-test code to a test item.
pub(crate) fn check(files: &[SourceFile], diagnostics: &mut Vec<CheckDiagnostic>) {
    let tests = collect(files);
    if tests.fns.is_empty() && tests.paths.is_empty() {
        return;
    }
    for file in files {
        for item in &file.items {
            if is_test(&item.attrs) {
                continue;
            }
            let pkg = file.package_id.as_deref();
            let mut scan = |owner: &str, e: &Expr| scan_expr(&tests, pkg, owner, e, diagnostics);
            match &item.kind {
                TopItemKind::Fn(d) | TopItemKind::GhostFn(d) => fn_decl(d, &d.sig.name, &mut scan),
                TopItemKind::Impl(imp) => {
                    let path = imp.path.display_str();
                    for m in &imp.members {
                        if is_test(&m.attrs) {
                            continue;
                        }
                        match &m.kind {
                            ImplMemberKind::Fn(d) | ImplMemberKind::GhostFn(d) => {
                                fn_decl(d, &format!("{path}::{}", d.sig.name), &mut scan)
                            }
                            ImplMemberKind::Const(c) => {
                                value(&c.value, &format!("{path}::{}", c.name), &mut scan)
                            }
                            ImplMemberKind::Import(_) => {}
                        }
                    }
                }
                TopItemKind::Const(c) => value(&c.value, &c.name, &mut scan),
                TopItemKind::Struct(s) => struct_decl(s, &mut scan),
                TopItemKind::Spec(sp) => {
                    let path = sp.path.display_str();
                    for m in &sp.members {
                        match &m.kind {
                            SpecMemberKind::FnSig(sig) => contracts(
                                &sig.contracts,
                                &format!("{path}::{}", sig.name),
                                &mut scan,
                            ),
                            SpecMemberKind::GhostFn(d) => {
                                fn_decl(d, &format!("{path}::{}", d.sig.name), &mut scan)
                            }
                            SpecMemberKind::Struct(s) => struct_decl(s, &mut scan),
                            SpecMemberKind::Const(c) => {
                                value(&c.value, &format!("{path}::{}", c.name), &mut scan)
                            }
                            _ => {}
                        }
                    }
                }
                TopItemKind::ExternBlock(ex) => {
                    for sig in &ex.fns {
                        contracts(&sig.contracts, &sig.name, &mut scan);
                    }
                }
                TopItemKind::Enum(_) | TopItemKind::TypeAlias(_) => {}
            }
        }
    }
}

fn fn_decl(d: &FnDecl, owner: &str, scan: &mut impl FnMut(&str, &Expr)) {
    contracts(&d.sig.contracts, owner, scan);
    visit::block(&d.body, &mut |e| scan(owner, e));
}

fn value(e: &Expr, owner: &str, scan: &mut impl FnMut(&str, &Expr)) {
    visit::expr(e, &mut |x| scan(owner, x));
}

fn struct_decl(s: &StructDecl, scan: &mut impl FnMut(&str, &Expr)) {
    contracts(&s.invariants, &s.name, scan);
}

fn contracts(cs: &[ContractClause], owner: &str, scan: &mut impl FnMut(&str, &Expr)) {
    for c in cs {
        visit::expr(&c.expr, &mut |e| scan(owner, e));
    }
}

/// Checks one expression node (the walk visits every sub-expression).
fn scan_expr(
    tests: &TestItems,
    pkg: Option<&str>,
    owner: &str,
    e: &Expr,
    diagnostics: &mut Vec<CheckDiagnostic>,
) {
    let target = match &e.kind {
        ExprKind::Ident(n) if tests.fns.contains(n) => Some(n.clone()),
        ExprKind::Path(p) => {
            let d = p.display_str();
            (tests.fns.contains(&d) || tests.paths.contains(&d)).then_some(d)
        }
        ExprKind::Call { callee, .. } => match &callee.kind {
            ExprKind::Field { name, .. }
                if tests
                    .methods
                    .contains(&(pkg.map(str::to_string), name.clone())) =>
            {
                Some(format!(".{name}()"))
            }
            _ => None,
        },
        _ => None,
    };
    if let Some(target) = target {
        diagnostics.push(CheckDiagnostic {
            code: "E0318",
            severity: "error",
            symbol: owner.to_string(),
            message: format!(
                "non-test code `{owner}` references test item `{target}`: `@test` / `@sim_test` code is not verified and may only be used from test code"
            ),
            span: e.span,
        });
    }
}

#[cfg(test)]
mod tests {
    use crate::{CheckOptions, check_workspace};
    use trout_syntax::parse_source;

    fn e0318(src: &str) -> Vec<String> {
        let file = parse_source(src).unwrap();
        check_workspace(&[file], &[], CheckOptions::default())
            .diagnostics
            .into_iter()
            .filter(|d| d.code == "E0318")
            .map(|d| d.message)
            .collect()
    }

    const TEST_FN: &str = "@test\nfn t() -> i64 {\n    1\n}\n\n";

    #[test]
    fn non_test_call_to_a_test_function_is_rejected() {
        let errs = e0318(&format!("{TEST_FN}pub fn f() -> i64 {{\n    t()\n}}\n"));
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(
            errs[0].contains("non-test code `f` references test item `t`"),
            "{errs:?}"
        );
    }

    #[test]
    fn non_test_call_to_a_test_impl_method_is_rejected() {
        let src = "struct S {\n    v: i64,\n}\n\n@test\nimpl S {\n    fn probe(self) -> i64 {\n        self.v\n    }\n}\n\n\
                   pub fn f(s: S) -> i64 {\n    s.probe()\n}\n";
        let errs = e0318(src);
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(errs[0].contains("`.probe()`"), "{errs:?}");

        let member = "struct S {\n    v: i64,\n}\n\nimpl S {\n    @test\n    fn probe(self) -> i64 {\n        self.v\n    }\n\n    fn get(self) -> i64 {\n        self.probe()\n    }\n}\n";
        let errs = e0318(member);
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(errs[0].contains("`S::get`"), "{errs:?}");
    }

    #[test]
    fn test_methods_of_another_package_do_not_match_by_name() {
        let mut dep = parse_source(
            "struct S {\n    v: i64,\n}\n\n@test\nimpl S {\n    fn get(self) -> i64 {\n        self.v\n    }\n}\n",
        )
        .unwrap();
        dep.package_id = Some("a".into());
        let app = parse_source(
            "struct T {\n    v: i64,\n}\n\nimpl T {\n    fn get(self) -> i64 {\n        self.v\n    }\n}\n\n\
             pub fn f(x: T) -> i64 {\n    x.get()\n}\n",
        )
        .unwrap();
        let errs: Vec<_> = check_workspace(&[dep.clone(), app], &[], CheckOptions::default())
            .diagnostics
            .into_iter()
            .filter(|d| d.code == "E0318")
            .collect();
        assert!(errs.is_empty(), "{errs:?}");

        // In the defining package the same call is refused.
        let mut own = parse_source("pub fn f(x: S) -> i64 {\n    x.get()\n}\n").unwrap();
        own.package_id = Some("a".into());
        let errs: Vec<_> = check_workspace(&[dep, own], &[], CheckOptions::default())
            .diagnostics
            .into_iter()
            .filter(|d| d.code == "E0318")
            .collect();
        assert_eq!(errs.len(), 1, "{errs:?}");
    }

    #[test]
    fn contract_reference_to_a_test_function_is_rejected() {
        let errs = e0318(&format!(
            "{TEST_FN}pub fn f(x: i64) -> i64\n  req x >= t()\n{{\n    x\n}}\n"
        ));
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(errs[0].contains("`f`"), "{errs:?}");
    }

    #[test]
    fn const_reference_to_a_test_function_is_rejected() {
        let errs = e0318(&format!("{TEST_FN}const C: i64 = t()\n"));
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(errs[0].contains("non-test code `C`"), "{errs:?}");
    }

    #[test]
    fn test_code_may_call_test_and_non_test_code() {
        let src = format!(
            "pub fn helper() -> i64 {{\n    2\n}}\n\n{TEST_FN}@test\nfn u() -> i64 {{\n    t() + helper()\n}}\n\n\
             @sim_test\nfn s() -> i64 {{\n    t()\n}}\n"
        );
        assert!(e0318(&src).is_empty());
    }
}
