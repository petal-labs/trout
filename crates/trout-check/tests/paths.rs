use std::path::Path;
use trout_check::paths::{file_uri, path_from_uri};
use trout_check::resolve_project;

#[test]
fn file_uri_round_trips_reserved_bytes_and_windows_drives() {
    let dir = std::env::temp_dir().join(format!("trout URI #{} % 雪", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let uri = file_uri(&dir);
    assert!(
        uri.contains("%20")
            && uri.contains("%23")
            && uri.contains("%25")
            && uri.contains("%E9%9B%AA"),
        "{uri}"
    );
    assert_eq!(
        path_from_uri(&uri).unwrap().canonicalize().unwrap(),
        dir.canonicalize().unwrap()
    );
    let local = uri.replacen("file://", "file://localhost", 1);
    assert_eq!(path_from_uri(&local), path_from_uri(&uri));
    for spelling in [r"\\server\share\trout a", r"\\?\UNC\server\share\trout a"] {
        assert_eq!(
            file_uri(Path::new(spelling)),
            "file://server/share/trout%20a"
        );
    }
    let win = file_uri(Path::new(r"C:\Trout work\a#b.tr"));
    assert_eq!(win, "file:///C:/Trout%20work/a%23b.tr");
    assert_eq!(file_uri(&path_from_uri(&win).unwrap()), win);
    for invalid in [
        "https://example.com/a",
        "file:///a%GG",
        "file:///a%00b",
        "file:///a%2Fb",
        "file:///a?query",
    ] {
        assert!(path_from_uri(invalid).is_none(), "{invalid}");
    }
    std::fs::remove_dir(dir).unwrap();
}

#[test]
fn manifest_resolves_portable_entry_separators_and_canonical_module_identity() {
    let dir = std::env::temp_dir().join(format!("trout-path-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/main.tr"), "fn main() {}\n").unwrap();
    std::fs::write(
        dir.join("trout.toml"),
        "[package]\nentry = \"src\\\\main.tr\"\n",
    )
    .unwrap();
    let project = resolve_project(&dir).unwrap();
    assert_eq!(
        project.files[0].0,
        dir.join("src/main.tr").canonicalize().unwrap()
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn native_layouts_distinguish_lp64_and_llp64() {
    use trout_check::{TARGET_ARITH_PROFILE, TargetProfile, layout::primitive_layout_for_target};
    for profile in [
        TargetProfile::LINUX_X64,
        TargetProfile::LINUX_ARM64,
        TargetProfile::MACOS_ARM64,
    ] {
        assert!(!profile.is_wasm());
        assert!(!profile.is_wasi());
        assert!(!profile.is_freestanding_wasm());
        assert_eq!(
            primitive_layout_for_target("usize", profile),
            Some(profile.pointer)
        );
        assert_eq!(
            (
                profile.pointer.size,
                profile.pointer.align,
                profile.stack_align
            ),
            (8, 8, 16)
        );
        assert_eq!(profile.arithmetic, TARGET_ARITH_PROFILE);
        assert_eq!(
            (profile.object_extension, profile.executable_extension),
            ("o", "")
        );
    }
    let windows = TargetProfile::WINDOWS_X64;
    assert_eq!(TargetProfile::for_triple(windows.triple), Ok(windows));
    assert_eq!(windows.arithmetic, "llp64-ieee754-strict-v0.3");
    assert_eq!(windows.stack_align, 16);
    assert_eq!((windows.pointer.size, windows.pointer.align), (8, 8));
    assert_eq!((windows.c_long.size, windows.c_long.align), (4, 4));
    for name in ["usize", "i64", "f64", "u32", "i128", "Slice"] {
        assert_eq!(
            primitive_layout_for_target(name, windows),
            trout_check::primitive_layout(name)
        );
    }
    for bad in [
        "x86_64-pc-windows-gnu",
        "aarch64-pc-windows-msvc",
        "i686-pc-windows-msvc",
    ] {
        assert!(TargetProfile::for_triple(bad).unwrap_err().contains(bad));
    }
    assert_eq!(
        (windows.object_extension, windows.executable_extension),
        ("obj", "exe")
    );
}

#[test]
fn wasm_layouts_use_32_bit_pointers_and_trout_word_arithmetic() {
    use trout_check::{
        TARGET_ARITH_PROFILE, TargetProfile,
        layout::{TypeLayout, primitive_layout_for_target},
    };
    let unsupported = TargetProfile::for_triple("wasm64-unknown-unknown").unwrap_err();
    for (triple, profile, wasi) in [
        ("wasm32-wasip1", TargetProfile::WASM32_WASIP1, true),
        (
            "wasm32-unknown-unknown",
            TargetProfile::WASM32_UNKNOWN,
            false,
        ),
    ] {
        assert_eq!(TargetProfile::for_triple(triple), Ok(profile));
        assert!(unsupported.contains(triple));
        assert!(profile.is_wasm());
        assert_eq!(profile.is_wasi(), wasi);
        assert_eq!(profile.is_freestanding_wasm(), !wasi);
        assert_eq!(profile.pointer, TypeLayout { size: 4, align: 4 });
        assert_eq!(profile.stack_align, 16);
        assert_eq!(
            profile.llvm_datalayout,
            "e-m:e-p:32:32-p10:8:8-p20:8:8-i64:64-n32:64-S128-ni:1:10:20"
        );
        assert_eq!(
            (profile.object_extension, profile.executable_extension),
            ("o", "wasm")
        );
        assert_eq!(profile.arithmetic, TARGET_ARITH_PROFILE);
        for ty in ["usize", "i64", "f64"] {
            assert_eq!(
                primitive_layout_for_target(ty, profile),
                Some(TypeLayout { size: 8, align: 8 })
            );
        }
    }
}

#[test]
fn protocol_paths_reject_ambiguous_references_and_deduplicate_aliases() {
    for bad in [
        "file:///a#b",
        "file:///a%",
        "file:///a%2f",
        "file:////server/share",
        "file://user@server/share",
        "file://./pipe/file",
        "file:///C:relative",
        "file:///a\\b",
    ] {
        assert!(path_from_uri(bad).is_none(), "{bad}");
    }
    let path = std::env::current_dir().unwrap().join("Cargo.toml");
    let first = path.display().to_string();
    let alt = path
        .parent()
        .unwrap()
        .join("./Cargo.toml")
        .display()
        .to_string();
    let inputs = vec![first.clone(), alt];
    assert_eq!(trout_check::paths::unique_inputs(&inputs), vec![&first]);
    assert_eq!(
        file_uri(
            &path_from_uri(&file_uri(&path).replacen("file://", "FILE://LOCALHOST", 1)).unwrap()
        ),
        file_uri(&path)
    );
}

#[cfg(windows)]
#[test]
fn drive_and_unc_uri_variants_decode_to_native_paths() {
    for uri in ["file:///c%3a/work/a%25.tr", r"file:///c:\work\a%25.tr"] {
        assert_eq!(
            file_uri(&path_from_uri(uri).unwrap()),
            "file:///C:/work/a%25.tr"
        );
    }
    assert_eq!(
        path_from_uri("file://server/share/a%23.tr").unwrap(),
        Path::new(r"\\server\share\a#.tr")
    );
    for bad in [
        "file:///C:/a%5Cb",
        "file:///C:/nul",
        "file:///C:/a:stream",
        "file://server/",
    ] {
        assert!(path_from_uri(bad).is_none(), "{bad}");
    }
}
