//! Keep test code out of non-test code (`E0318`): code outside `@test` / `@sim_test` items
//! may not call or name an `@test` / `@sim_test` function or a member of a test impl. Test
//! code is not verified, so a reference from non-test code would run unverified code.
//!
//! The check runs on the linked workspace, where every cross-package reference has been
//! rewritten to the target's resolved (package-qualified) name. Lowering resolves calls by
//! bare name (methods by member name, paths by their last segment), so the check matches
//! the same way: within the caller's own package, any identifier, path whose last segment,
//! or field/method access whose name is a test function or test member's is refused.
//! Across packages, only exact package-qualified (`pkg__…`) names match identifiers and
//! paths, so one package's test names never match another package's code by accident; a
//! field or method access by another package's test member name that no non-test member
//! or struct field anywhere has is refused, since it can only resolve to the stripped test
//! member.
//!
//! This check is the diagnostic; the guarantee is structural: non-test builds strip test
//! code (`crate::test_items`), so a reference this check misses fails to compile.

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
    /// `(package, member name)` of those members, for method and field access; `None` is
    /// the root package.
    methods: BTreeSet<(Option<String>, String)>,
    /// `(package, bare name)` of test functions and test members, for identifiers and the
    /// last segment of paths.
    names: BTreeSet<(Option<String>, String)>,
    /// Names of non-test impl members and of struct fields, in every package: a field or
    /// method access by one of these may resolve to non-test code.
    non_test_members: BTreeSet<String>,
}

use crate::test_items::is_test_attrs as is_test;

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
                    items
                        .names
                        .insert((file.package_id.clone(), d.sig.name.clone()));
                }
                TopItemKind::Struct(s) => {
                    for f in &s.fields {
                        items.non_test_members.insert(f.name.clone());
                    }
                }
                TopItemKind::Spec(sp) => {
                    for m in &sp.members {
                        if let SpecMemberKind::Struct(s) = &m.kind {
                            for f in &s.fields {
                                items.non_test_members.insert(f.name.clone());
                            }
                        }
                    }
                }
                TopItemKind::Impl(imp) => {
                    let path = imp.path.display_str();
                    for m in &imp.members {
                        if !(item_test || is_test(&m.attrs)) {
                            if let Some(name) = member_name(m) {
                                items.non_test_members.insert(name.to_string());
                            }
                            continue;
                        }
                        if let Some(name) = member_name(m) {
                            items.paths.insert(format!("{path}::{name}"));
                            let key = (file.package_id.clone(), name.to_string());
                            items.methods.insert(key.clone());
                            items.names.insert(key);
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
    test_specs(files, diagnostics);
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

/// A spec is a contract, never test code: it is never stripped and the spec lock covers
/// it, so `@test` / `@sim_test` on one is refused rather than silently meaningless.
fn test_specs(files: &[SourceFile], diagnostics: &mut Vec<CheckDiagnostic>) {
    for item in files.iter().flat_map(|f| &f.items) {
        if let TopItemKind::Spec(sp) = &item.kind
            && is_test(&item.attrs)
        {
            let name = sp.path.display_str();
            diagnostics.push(CheckDiagnostic {
                code: "E0318",
                severity: "error",
                symbol: name.clone(),
                message: format!(
                    "spec `{name}` is marked `@test` / `@sim_test`: a spec is a contract that non-test code is verified against, never test code"
                ),
                span: item.span,
            });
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
    let local = |name: &str, set: &BTreeSet<(Option<String>, String)>| {
        set.contains(&(pkg.map(str::to_string), name.to_string()))
    };
    // Graph-wide, only a full package-qualified name matches: a bare name or a last
    // segment matches only the caller's own package's test items, so a test name in one
    // package never breaks another package's locals, fields or functions.
    let qualified = |name: &str| name.starts_with("pkg__");
    let target = match &e.kind {
        // The checker rewrites a call of a generic method (`s.probe[T](x)`) to a call of
        // `Type::probe` named by an identifier, so such an identifier is a method access.
        ExprKind::Ident(n) if n.contains("::") => {
            let (_, last) = n.rsplit_once("::").unwrap_or(("", n));
            ((qualified(n) && tests.paths.contains(n))
                || local(last, &tests.methods)
                || (tests.methods.iter().any(|(_, m)| m == last)
                    && !tests.non_test_members.contains(last)))
            .then(|| format!(".{last}"))
        }
        ExprKind::Ident(n) if (qualified(n) && tests.fns.contains(n)) || local(n, &tests.names) => {
            Some(n.clone())
        }
        ExprKind::Path(p) => {
            let d = p.display_str();
            let last = p.last_ident();
            ((qualified(&d) && (tests.fns.contains(&d) || tests.paths.contains(&d)))
                || local(last, &tests.names))
            .then_some(d)
        }
        // Any field or method access by a same-package test member's name, whatever
        // encloses it (`s.probe()`, `s.probe[T](x)`, `(s.probe)()`, a bare `s.probe`).
        // Across packages, an access by another package's test member name that no
        // non-test member or field anywhere has can only resolve to that test member,
        // which non-test builds strip.
        ExprKind::Field { name, .. }
            if local(name, &tests.methods)
                || (tests.methods.iter().any(|(_, m)| m == name)
                    && !tests.non_test_members.contains(name)) =>
        {
            Some(format!(".{name}"))
        }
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
        assert!(errs[0].contains("`.probe`"), "{errs:?}");

        let member = "struct S {\n    v: i64,\n}\n\nimpl S {\n    @test\n    fn probe(self) -> i64 {\n        self.v\n    }\n\n    fn get(self) -> i64 {\n        self.probe()\n    }\n}\n";
        let errs = e0318(member);
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(errs[0].contains("`S::get`"), "{errs:?}");
    }

    const TEST_IMPL: &str = "struct S {\n    v: i64,\n}\n\n@test\nimpl S {\n    fn probe[T](self, x: T) -> i64 {\n        self.v\n    }\n\n    fn mk() -> i64 {\n        1\n    }\n}\n\n";

    fn one_e0318(src: &str, target: &str) {
        let errs = e0318(src);
        assert_eq!(errs.len(), 1, "{src}\n{errs:?}");
        assert!(errs[0].contains(target), "{errs:?}");
    }

    #[test]
    fn generic_method_call_with_brackets_is_rejected() {
        one_e0318(
            &format!("{TEST_IMPL}pub fn f(s: S) -> i64 {{\n    s.probe[i64](1)\n}}\n"),
            "`.probe`",
        );
    }

    #[test]
    fn grouped_or_uncalled_method_access_is_rejected() {
        one_e0318(
            &format!("{TEST_IMPL}pub fn f(s: S) -> i64 {{\n    (s.probe)(1)\n}}\n"),
            "`.probe`",
        );
        one_e0318(
            &format!("{TEST_IMPL}pub fn f(s: S) -> i64 {{\n    let g = s.probe;\n    1\n}}\n"),
            "`.probe`",
        );
    }

    #[test]
    fn bare_name_of_a_test_member_is_rejected() {
        let src = "impl S {\n    @test\n    fn mk() -> i64 {\n        1\n    }\n\n    fn get() -> i64 {\n        mk()\n    }\n}\n";
        one_e0318(
            &format!("struct S {{\n    v: i64,\n}}\n\n{src}"),
            "test item `mk`",
        );
    }

    #[test]
    fn path_ending_in_a_test_item_name_is_rejected() {
        one_e0318(
            &format!("{TEST_FN}pub fn f() -> i64 {{\n    crate::t()\n}}\n"),
            "test item `crate::t`",
        );
        one_e0318(
            &format!("{TEST_IMPL}pub fn f() -> i64 {{\n    other::S::mk()\n}}\n"),
            "test item `other::S::mk`",
        );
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
    fn a_consumer_test_name_never_matches_inside_a_dependency() {
        let mut dep = parse_source(
            "struct S {\n    v: i64,\n}\n\nimpl S {\n    fn make() -> i64 {\n        1\n    }\n}\n\n\
             pub fn f(make: i64) -> i64 {\n    S::make() + make\n}\n",
        )
        .unwrap();
        dep.package_id = Some("a".into());
        let mut app = parse_source("@test\nfn make() -> i64 {\n    2\n}\n").unwrap();
        app.package_id = Some("app".into());
        let errs: Vec<_> = check_workspace(&[dep, app], &[], CheckOptions::default())
            .diagnostics
            .into_iter()
            .filter(|d| d.code == "E0318")
            .collect();
        assert!(errs.is_empty(), "{errs:?}");
    }

    #[test]
    fn a_test_attribute_on_a_spec_is_rejected() {
        for attr in ["@test", "@sim_test"] {
            let errs = e0318(&format!(
                "{attr}\nspec pol {{\n    pub fn f(x: i64) -> i64\n      ens ret >= 1\n}}\n"
            ));
            assert_eq!(errs.len(), 1, "{errs:?}");
            assert!(errs[0].contains("spec `pol`"), "{errs:?}");
        }
        assert!(e0318("spec pol {\n    pub fn f(x: i64) -> i64\n}\n").is_empty());
    }

    #[test]
    fn spec_attributes_are_part_of_the_spec_lock() {
        let lock = |src: &str| {
            crate::compute_spec_lock(
                &[parse_source(src).unwrap()],
                &[],
                &crate::VerifierPolicy::default(),
            )
            .spec_closures["pol"]
                .clone()
        };
        let spec = "spec pol {\n    pub fn f(x: i64) -> i64\n}\n";
        assert_ne!(lock(spec), lock(&format!("@test\n{spec}")));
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
