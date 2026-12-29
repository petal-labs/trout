//! Compile a header-free C reference. No Windows SDK or linker is needed here.
use std::io::Write;
use std::process::{Command, Stdio};
use trout_check::TargetProfile;

#[test]
fn msvc_layout_matches_clang() {
    let t = TargetProfile::WINDOWS_X64;
    let mut clang = Command::new("clang")
        .args([
            "-target",
            t.triple,
            "-x",
            "c",
            "-std=c11",
            "-S",
            "-emit-llvm",
            "-o",
            "-",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("Clang is required for the Windows ABI reference");
    write!(
        clang.stdin.take().unwrap(),
        r#"
        _Static_assert(sizeof(void*) == {} && _Alignof(void*) == {}, "pointer");
        _Static_assert(sizeof(long) == {} && _Alignof(long) == {}, "long");
        struct boundary {{ long count; void *data; long long offset; }};
        _Static_assert(__builtin_offsetof(struct boundary, data) == 8, "data");
        _Static_assert(__builtin_offsetof(struct boundary, offset) == 16, "offset");
        _Static_assert(sizeof(struct boundary) == 24 && _Alignof(struct boundary) == 8, "record");
    "#,
        t.pointer.size,
        t.pointer.align,
        t.c_long.size,
        t.c_long.align
    )
    .unwrap();
    let out = clang.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ir = String::from_utf8(out.stdout).unwrap();
    assert!(
        ir.contains(&format!("target datalayout = \"{}\"", t.llvm_datalayout)),
        "{ir}"
    );
}

#[test]
fn spec_locks_are_portable_within_each_policy() {
    use trout_check::{VerifierPolicy, compute_spec_lock, verify_against_baseline};
    let files = [
        trout_syntax::parse_source(include_str!("../../../examples/prefix_sums/prefix.spec.tr"))
            .unwrap(),
        trout_syntax::parse_source(include_str!("../../../examples/prefix_sums/prefix.tr"))
            .unwrap(),
    ];
    let lock = |target| compute_spec_lock(&files, &[], &VerifierPolicy::for_target(target));
    let linux = lock(TargetProfile::LINUX_X64);
    let windows = lock(TargetProfile::WINDOWS_X64);
    assert_eq!(
        linux.to_lockfile_text(),
        include_str!("../../../examples/prefix_sums/trout.lock.spec").replace("\r\n", "\n")
    );
    for other in [
        TargetProfile::MACOS_ARM64,
        TargetProfile::LINUX_ARM64,
        TargetProfile::WASM32_UNKNOWN,
        TargetProfile::WASM32_WASIP1,
    ] {
        assert_eq!(lock(other), linux);
    }
    assert_eq!(
        windows.manifest_hash,
        "sha256:dd36f6618c227473869b15aa9559d07a82865493efaafb50f32ed4558d914534"
    );
    assert!(
        verify_against_baseline(&windows, &linux, None)
            .iter()
            .any(|v| v.code == "L0101" && v.message.contains("llp64"))
    );
    assert_eq!(
        compute_spec_lock(&files, &[], &VerifierPolicy::default()),
        lock(TargetProfile::host().unwrap())
    );
}
