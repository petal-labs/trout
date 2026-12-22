use std::collections::BTreeSet;
use trout_check::{CheckOptions, TroutManifest, check_workspace, layout_of_slice, resolve_project};
use trout_syntax::parse_source;

#[test]
fn malformed_policy_values_identify_the_offending_line() {
    for line in ["name", "name = unquoted", "entry = []", "version = 42"] {
        let err = TroutManifest::parse_toml(&format!("[package]\n{line}")).unwrap_err();
        assert!(err.to_string().contains("[E0149] trout.toml:2:"));
    }
    for (section, assignment) in [
        ("verify", "strict = 0"),
        ("verify", "rlimit = -1"),
        ("verify", "rlimit = 18446744073709551616"),
        ("trust", "modules = true"),
        ("trust", "modules = [42]"),
    ] {
        let err = TroutManifest::parse_toml(&format!("[{section}]\n{assignment}")).unwrap_err();
        assert_eq!(err.code, "E0149");
        assert!(err.message.contains("trout.toml:2:"));
    }
    let m =
        TroutManifest::parse_toml("[package]\nname = \"a#b\" # comment\n[verify]\nstrict = false")
            .unwrap();
    assert_eq!(m.package_name, "a#b");
    assert!(!m.strict);
}

#[test]
fn resolver_distinguishes_missing_manifest_entry_and_invalid_source() {
    let dir = std::env::temp_dir().join(format!("trout_resolver_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    assert_eq!(resolve_project(&dir).unwrap_err().code, "E0148");
    std::fs::write(dir.join("trout.toml"), "[package]\nentry = \"entry.tr\"").unwrap();
    assert_eq!(resolve_project(&dir).unwrap_err().code, "E0150");
    std::fs::write(dir.join("entry.tr"), "fn unfinished(").unwrap();
    assert_eq!(resolve_project(&dir).unwrap_err().code, "E0101");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn checks_effects_aliases_and_nested_boundary_contracts() {
    for (source, expected) in [
        ("fn f(x: i64) { call(mut x, x) }", "E0304"),
        ("fn f() { child().await }", "E0315"),
        (
            "fn f(mut t: TaskPool) { async scope(mut t) |s| { s.spawn(child()) } }",
            "E0315",
        ),
        ("fn f[!E: Async]() {}", "E0313"),
        ("fn f() { caller[!Async]() }", "E0313"),
        ("fn f(mut p: @stack) { p.alloc_slice[i64](1,0) }", "E0311"),
        (
            "fn f(p: @stack) ! Alloc(p) { p.alloc_slice[i64](1,0) }",
            "E0310",
        ),
        (
            "@unverified\nfn f(x: i64) -> i64 ens (old(x) as int) > 0 { x }",
            "V0302",
        ),
        (
            "@unverified\nfn f(xs: Slice[i64]) -> bool ens forall i in xs => i > 0 { true }",
            "V0302",
        ),
    ] {
        let file = parse_source(source).unwrap();
        let out = check_workspace(&[file], &[], CheckOptions::default());
        let codes: BTreeSet<_> = out.diagnostics.iter().map(|d| d.code).collect();
        assert!(codes.contains(expected), "{source}: {codes:?}");
    }
}

#[test]
fn layouts_include_padding_and_detect_unknown_or_overflowing_allocations() {
    for (ty, size, align) in [
        ("u8", 1, 1),
        ("u16", 2, 2),
        ("char", 4, 4),
        ("usize", 8, 8),
        ("DetachedHandle", 16, 8),
        ("DetachedIdx", 16, 8),
        ("DetachedSpan", 16, 8),
        ("SlotPool", 32, 8),
        ("unit", 0, 1),
    ] {
        assert_eq!(layout_of_slice(ty, 2), Some(16 + align - 1 + 2 * size));
    }
    assert_eq!(layout_of_slice("Missing", 1), None);
    assert_eq!(layout_of_slice("i64", u64::MAX), None);
}
