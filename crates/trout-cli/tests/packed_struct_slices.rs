//! Slices of all-scalar structs use the `trout query layout` element size and offsets
//! on every backend.

use std::fs;
use std::process::Command;

fn trout(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_trout"))
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn scalar_struct_slices_use_canonical_layout_on_every_backend() {
    let dir = std::env::temp_dir().join(format!("trout-packed-structs-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("trout.toml"),
        "[package]\nname = \"packed\"\nversion = \"0.1.0\"\nentry = \"main.tr\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("main.tr"),
        include_str!("fixtures/packed_struct_slices.tr"),
    )
    .unwrap();

    let layout = trout(&dir, &["query", "layout", "--json"]);
    let text = String::from_utf8_lossy(&layout.stdout).replace(' ', "");
    assert!(text.contains("\"size\":16"), "{text}");
    assert!(text.contains("\"size\":8"), "{text}");

    let interp = trout(&dir, &["run"]);
    assert!(
        interp.status.success(),
        "interp: {}{}",
        String::from_utf8_lossy(&interp.stdout),
        String::from_utf8_lossy(&interp.stderr)
    );
    for flag in [&["--backend", "cranelift"][..], &["--release"][..]] {
        let mut args = vec!["build", "--bin", "-o", "packed"];
        args.extend_from_slice(flag);
        let build = trout(&dir, &args);
        assert!(
            build.status.success(),
            "{}",
            String::from_utf8_lossy(&build.stderr)
        );
        let run = Command::new(dir.join("packed")).output().unwrap();
        assert_eq!(run.status.code(), Some(0), "{flag:?}");
        assert_eq!(
            String::from_utf8_lossy(&run.stdout).trim(),
            "ok",
            "{flag:?}"
        );
    }
    fs::remove_dir_all(dir).unwrap();
}
