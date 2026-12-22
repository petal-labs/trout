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
fn target_layouts_keep_the_frozen_lp64_policy_and_reserve_windows() {
    use trout_check::{TARGET_ARITH_PROFILE, TargetProfile, layout::primitive_layout_for_target};
    for profile in [TargetProfile::LINUX_X64, TargetProfile::MACOS_ARM64] {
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
    let reserved = TargetProfile::WINDOWS_X64;
    assert!(TargetProfile::for_triple(reserved.triple).is_err());
    assert_eq!(
        (reserved.object_extension, reserved.executable_extension),
        ("obj", "exe")
    );
}
