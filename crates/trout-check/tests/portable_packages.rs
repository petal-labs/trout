//! Native filesystem identity is kept separate from portable package identifiers.
use std::{
    fs,
    path::{Path, PathBuf},
};
use trout_check::pkg::{compute_tree_merkle_hash, write_atomic};
use trout_check::{ResolveOptions, TroutManifest, resolve_project, resolve_workspace};

fn fixture(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("trout-portable-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(path.join("src")).unwrap();
    fs::write(
        path.join("trout.toml"),
        "[package]\nname = \"app\"\nversion = \"1.0.0\"\n",
    )
    .unwrap();
    fs::write(path.join("src/main.tr"), "fn main() {}\n").unwrap();
    path
}

fn source_hash(path: &Path) -> String {
    resolve_workspace(path, &ResolveOptions::default())
        .unwrap()
        .packages["app"]
        .source_hash
        .clone()
}

#[test]
fn checkout_normalization_leaves_signed_bytes_and_literal_contents_alone() {
    let root = fixture("bytes");
    let file = root.join("src/main.tr");
    let source = "// comment\r\nfn main() { let _s = \"a\\r\\nb\" }\r\n";
    fs::write(&file, source).unwrap();
    let raw = compute_tree_merkle_hash(&root).unwrap();
    let normalized = source_hash(&root);
    fs::write(&file, source.replace("\r\n", "\n")).unwrap();
    assert_eq!(normalized, source_hash(&root));
    assert_ne!(raw, compute_tree_merkle_hash(&root).unwrap());
    fs::write(&file, source.replace("\\r\\n", "\\n")).unwrap();
    assert_ne!(normalized, source_hash(&root));
    fs::write(&file, b"\0\xff\r\n").unwrap();
    let raw = compute_tree_merkle_hash(&root).unwrap();
    fs::write(&file, b"\0\xff\n").unwrap();
    assert_ne!(raw, compute_tree_merkle_hash(&root).unwrap());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn module_approval_checks_the_source_and_does_not_authorize_a_sibling() {
    let root = fixture("trust");
    fs::write(
        root.join("src/main.tr"),
        "trusted extern \"C\" {\n fn native() -> i64 ! FFI\n}\nfn main() {}\n",
    )
    .unwrap();
    fs::write(root.join("src/other.tr"), "fn other() {}\n").unwrap();
    for path in [
        r".\\src\\.\\main.tr",
        "src/main.tr",
        "src//main.tr",
        "src/other.tr",
        "ffi.win64",
    ] {
        fs::write(
            root.join("trout.toml"),
            format!("[package]\nname = \"app\"\n[trust]\nmodules = [\"{path}\"]\n"),
        )
        .unwrap();
        for locked in [false, true] {
            let result = if locked {
                resolve_workspace(&root, &ResolveOptions::default())
                    .unwrap()
                    .project_for_member("app")
            } else {
                resolve_project(&root)
            };
            if matches!(path, "src/other.tr" | "ffi.win64") {
                assert_eq!(result.unwrap_err().code, "L0102");
            } else {
                assert_eq!(result.unwrap().manifest.trust_modules, ["src/main.tr"]);
            }
        }
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn portable_names_refuse_native_prefixes_parent_traversal_and_devices() {
    for bad in [
        r"C:\src\main.tr",
        r"C:foo",
        r"\\\\server\share\main.tr",
        "/root",
        "./../other",
        "NUL.tr",
        "Com1",
        "aux.",
        "file:ads",
        "name ",
    ] {
        for (section, field) in [("trust", "modules"), ("workspace", "members")] {
            let text = format!("[{section}]\n{field} = [\"{bad}\"]\n");
            assert!(TroutManifest::parse_toml(&text).is_err(), "{text}");
        }
    }
}

#[test]
fn native_case_identity_never_silently_merges_two_distinct_files() {
    let root = fixture("case");
    let alias = root.join("src/Main.tr");
    if !alias.exists() {
        fs::write(alias, "fn other() {}").unwrap();
        assert_eq!(compute_tree_merkle_hash(&root).unwrap_err().code, "E0164");
    } else {
        assert_eq!(
            fs::read(alias).unwrap(),
            fs::read(root.join("src/main.tr")).unwrap()
        );
        assert!(compute_tree_merkle_hash(&root).is_ok());
    }
    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn non_utf8_and_literal_backslash_are_never_serialized_lossily() {
    use std::os::unix::ffi::OsStrExt;
    let root = fixture("invalid");
    for bad in [b"x\xff.tr".as_slice(), br"src\main.tr"] {
        let file = root.join(std::ffi::OsStr::from_bytes(bad));
        match fs::write(&file, "") {
            Ok(()) => {}
            // APFS rejects ill-formed UTF-8 at creation (Darwin EILSEQ).
            // Still exercise the literal backslash on this filesystem.
            #[cfg(target_os = "macos")]
            Err(e) if file.to_str().is_none() && e.raw_os_error() == Some(92) => continue,
            Err(e) => panic!("creating {file:?}: {e}"),
        }
        assert_eq!(compute_tree_merkle_hash(&root).unwrap_err().code, "E0164");
        fs::remove_file(file).unwrap();
    }
    fs::remove_dir_all(root).unwrap();
}

#[cfg(any(unix, windows))]
#[test]
fn redirected_package_directories_cannot_escape_the_workspace() {
    let root = fixture("redirect");
    let outside = fixture("elsewhere");
    let link = root.join("escape");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    #[cfg(windows)]
    assert!(
        std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&link)
            .arg(&outside)
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(compute_tree_merkle_hash(&root).unwrap_err().code, "E0164");
    fs::write(
        root.join("trout.toml"),
        "[workspace]\nmembers = [\"escape\"]\n",
    )
    .unwrap();
    assert_eq!(
        resolve_workspace(&root, &ResolveOptions::default())
            .unwrap_err()
            .code,
        "E0164"
    );
    fs::remove_dir_all(root).unwrap();
    assert!(outside.join("trout.toml").is_file());
    fs::remove_dir_all(outside).unwrap();
}

#[test]
fn locked_reader_preserves_the_old_file_and_ordinary_readers_see_whole_versions() {
    use std::io::Read;
    let root = fixture("reader");
    let path = root.join("trout.lock");
    write_atomic(&path, b"old").unwrap();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let _reader = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&path)
            .unwrap();
        assert!(write_atomic(&path, b"blocked").is_err());
        assert!(trout_check::pkg::atomic::write_formatted(&path, b"blocked").is_err());
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 3);
    }
    let mut reader = fs::File::open(&path).unwrap();
    write_atomic(&path, b"new").unwrap();
    let mut before = Vec::new();
    reader.read_to_end(&mut before).unwrap();
    assert_eq!(before, b"old");
    assert_eq!(fs::read(&path).unwrap(), b"new");
    drop(reader);
    assert_eq!(fs::read_dir(&root).unwrap().count(), 3);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn concurrent_git_publication_and_failed_checkout_leave_only_complete_entries() {
    use std::process::Command;
    use trout_check::pkg::GitCache;
    let origin = fixture("git source");
    let cache = fixture("git cache");
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(&origin)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "core.autocrlf=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-qm", "test"]);
    let sha = git(&["rev-parse", "HEAD"]);
    let source = origin.to_str().unwrap();
    let client = GitCache::new(cache.clone(), false);
    let barrier = &std::sync::Barrier::new(4);
    std::thread::scope(|workers| {
        for _ in 0..4 {
            workers.spawn(|| {
                barrier.wait();
                let path = client.checkout_commit(source, &sha).unwrap();
                assert_eq!(
                    fs::read(path.join("src/main.tr")).unwrap(),
                    b"fn main() {}\n"
                );
            });
        }
    });
    assert!(client.checkout_commit(source, &"0".repeat(40)).is_err());
    for part in ["repos", "checkouts"] {
        assert_eq!(
            fs::read_dir(cache.join("git").join(part)).unwrap().count(),
            1
        );
    }
    fs::remove_dir_all(cache).unwrap();
    fs::remove_dir_all(origin).unwrap();
}
