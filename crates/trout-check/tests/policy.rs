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
        TroutManifest::parse_toml("[package]\nname = \"a-b\" # comment\n[verify]\nstrict = false")
            .unwrap();
    assert_eq!(m.package_name, "a-b");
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
        ("fn f[!E: Sync + Async]() {}", "E0313"),
        (
            "fn sync_only[!E: Sync]() ! E {}\nfn f() ! Async { sync_only[!Async]() }",
            "E0313",
        ),
        ("fn f() { caller[!Async]() }", "E0315"),
        (
            "fn fetch(x: i64) -> i64 ! Async { x }\nfn apply_sync(x: i64, f: fn(i64) -> i64) -> i64 { f(x) }\nfn run(x: i64) -> i64 ! Async { apply_sync(x, |v| fetch(v).await) }",
            "E0316",
        ),
        (
            "fn fetch(x: i64) -> i64 ! Async { x }\nfn apply_sync_bound[!E: Sync](x: i64, f: fn(i64) -> i64 ! E) -> i64 ! E { f(x) }\nfn run(x: i64) -> i64 ! Async { apply_sync_bound(x, |v| fetch(v).await) }",
            "E0313",
        ),
        (
            "fn retry[!E](x: i64, f: fn(i64) -> i64 ! E) -> i64 ! E { f(x) }\nfn bad(mut tasks: TaskPool, mut p: @stack) ! Async, Alloc(p) { async scope(mut tasks) |s| { let a = s.spawn(retry[!Async](1, |x| alloc_a(mut p, x).await)) let b = s.spawn(retry[!Async](2, |x| alloc_b(mut p, x).await)) s.try_join(a, b).await } }",
            "E0305",
        ),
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

#[test]
fn accepts_async_effect_polymorphism_and_computes_specialized_future_frames() {
    let src = r#"
        fn fetch(x: i64) -> i64 ! Async {
            let saved: i64 = x + 1
            let res: i64 = ping(saved).await
            res + saved
        }
        fn apply_twice[!E](x: i64, f: fn(i64) -> i64 ! E) -> i64 ! E {
            let first: i64 = f(x)
            let second: i64 = f(first)
            first + second
        }
        fn wait_then_apply[!E: Async](x: i64, f: fn(i64) -> i64 ! E) -> i64 ! E {
            let base: i64 = ping(x).await
            f(base)
        }
        fn run_pure(x: i64) -> i64 {
            apply_twice(x, |v| v * 2)
        }
        fn run_async(x: i64) -> i64 ! Async {
            let a: i64 = apply_twice[!Async](x, |v| fetch(v).await)
            let b: i64 = wait_then_apply(a, |v| fetch(v).await)
            a + b
        }
    "#;
    let file = parse_source(src).unwrap();
    let out = check_workspace(&[file], &[], CheckOptions::default());
    assert!(
        out.diagnostics.is_empty(),
        "expected no diagnostics for valid v0.3 async effect polymorphism, got {:?}",
        out.diagnostics
    );
    assert!(!out.async_frames.contains_key("run_pure"));
    assert!(out.async_frames.contains_key("fetch"));
    assert!(out.async_frames.contains_key("apply_twice[!Async]"));
    assert!(out.async_frames.contains_key("wait_then_apply"));
    assert!(out.async_frames.contains_key("run_async"));
    assert!(
        out.async_frames["run_async"].total_size
            > out.async_frames["apply_twice[!Async]"].total_size
    );
}
