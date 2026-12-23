//! `trout publish --dry-run`: staging, gates on the extracted archive, and outputs.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use trout_kernel::JsonVal;
use trout_lsp::json_rpc::{json_bool, json_obj_get, json_str, parse_json};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn trout_bin() -> &'static str {
    env!("CARGO_BIN_EXE_trout")
}

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/publish/pub-demo")
}

/// A fresh, empty directory owned by this test process.
fn scratch(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir =
        std::env::temp_dir().join(format!("trout-phase17-{}-{label}-{n}", std::process::id()));
    if dir.exists() {
        fs::remove_dir_all(&dir).unwrap();
    }
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// A working copy of the fixture package with build output and a secret next to it.
fn package(label: &str) -> PathBuf {
    let dir = scratch(label).join("pub-demo");
    copy_tree(&fixture_dir(), &dir);
    fs::create_dir_all(dir.join("target")).unwrap();
    fs::write(dir.join("target/stale.tr"), "fn stale() -> i64 { 0 }\n").unwrap();
    fs::write(dir.join(".env"), "TOKEN=do-not-ship\n").unwrap();
    dir
}

fn publish(dir: &Path, args: &[&str]) -> Output {
    Command::new(trout_bin())
        .arg("publish")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run trout publish")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn json_of(out: &Output) -> JsonVal {
    parse_json(&stdout(out)).unwrap_or_else(|e| {
        panic!(
            "stdout is not JSON ({e}):\n{}\nstderr:\n{}",
            stdout(out),
            stderr(out)
        )
    })
}

/// Whether the verify gate can pass here: it needs a working cvc5 for the verifier profile.
fn cvc5_available() -> bool {
    let out = Command::new(trout_bin())
        .args(["doctor", "--json"])
        .output()
        .expect("run trout doctor");
    let doc = parse_json(&String::from_utf8_lossy(&out.stdout)).expect("doctor JSON");
    json_obj_get(&doc, "cvc5")
        .and_then(|c| json_obj_get(c, "available"))
        .and_then(json_bool)
        .unwrap_or(false)
}

fn skip_without_cvc5(test: &str) -> bool {
    if cvc5_available() {
        return false;
    }
    eprintln!(
        "SKIPPED {test}: cvc5 is not installed, so the verify gate cannot pass (run `trout setup cvc5`)"
    );
    true
}

fn gate(report: &JsonVal, name: &str) -> Option<bool> {
    json_obj_get(report, "gates")
        .and_then(|g| json_obj_get(g, name))
        .and_then(json_bool)
}

#[test]
fn dry_run_text_lists_files_and_gates() {
    if skip_without_cvc5("dry_run_text_lists_files_and_gates") {
        return;
    }
    let dir = package("text");
    let out = publish(&dir, &["--dry-run"]);
    let text = stdout(&out);
    assert!(out.status.success(), "{text}\n{}", stderr(&out));
    let lines: Vec<String> = text
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect();
    assert_eq!(lines[0], "pub-demo 0.1.0 → trout:public");
    let files = lines.iter().find(|l| l.starts_with("files ")).unwrap();
    assert!(
        files.contains("LICENSE, README.md, src/lib.tr, trout.toml"),
        "{files}"
    );
    assert!(files.contains("(4 files,"), "{files}");
    let skipped = lines.iter().find(|l| l.starts_with("skipped ")).unwrap();
    assert_eq!(skipped, "skipped .env, notes.txt, target/");
    assert!(lines.iter().any(|l| l == "deps none"), "{text}");
    assert!(
        lines
            .iter()
            .any(|l| l == "effects none ffi: no @unverified: no"),
        "{text}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l == "proofs 1/1 obligations proved, 0 trust exemptions"),
        "{text}"
    );
    let archive = lines.iter().find(|l| l.starts_with("archive ")).unwrap();
    assert!(archive.starts_with("archive sha256:"), "{archive}");
    assert!(archive.contains("(pub-demo-0.1.0.tar,"), "{archive}");
    assert!(
        lines
            .iter()
            .any(|l| l == "gates fmt ✓ check ✓ verify ✓ test ✓"),
        "{text}"
    );
    assert_eq!(lines.last().unwrap(), "dry run: nothing was published");
}

#[test]
fn dry_run_json_fields() {
    let dir = package("json");
    let out = publish(&dir, &["--dry-run", "--json"]);
    let report = json_of(&out);
    for key in [
        "package",
        "version",
        "registry",
        "files",
        "skipped",
        "dependencies",
        "effects",
        "ffi",
        "unverified",
        "proof_counts",
        "source_tree_hash",
        "spec_closure_hash",
        "archive",
        "gates",
        "record",
    ] {
        assert!(
            json_obj_get(&report, key).is_some(),
            "missing `{key}` in {}",
            stdout(&out)
        );
    }
    assert_eq!(
        json_obj_get(&report, "package").and_then(json_str),
        Some("pub-demo")
    );
    assert_eq!(
        json_obj_get(&report, "registry").and_then(json_str),
        Some("trout:public")
    );
    assert_eq!(gate(&report, "fmt"), Some(true));
    assert_eq!(gate(&report, "check"), Some(true));
    assert_eq!(gate(&report, "test"), Some(true));

    if skip_without_cvc5("dry_run_json_fields (passing-verify part)") {
        // Without cvc5 the verifier profile cannot be derived: a failed verify gate, no
        // record, a clear error and a failing exit code.
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(gate(&report, "verify"), Some(false));
        assert!(matches!(
            json_obj_get(&report, "record"),
            Some(JsonVal::Null)
        ));
        assert!(stdout(&out).contains("cvc5"), "{}", stdout(&out));
        return;
    }
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(gate(&report, "verify"), Some(true));
    let record = json_obj_get(&report, "record").unwrap();
    assert_eq!(
        json_obj_get(record, "type").and_then(json_str),
        Some("trout.release.v1")
    );
    let toolchain = json_obj_get(record, "toolchain")
        .and_then(json_str)
        .unwrap();
    assert!(toolchain.starts_with("trout "), "{toolchain}");
    assert!(toolchain.contains('+'), "{toolchain}");
    let profile = json_obj_get(record, "verifier_profile")
        .and_then(json_str)
        .unwrap();
    assert!(profile.starts_with("cvc5 "), "{profile}");
    assert!(profile.contains(";rlimit="), "{profile}");
    assert!(matches!(
        json_obj_get(record, "proof_manifest"),
        Some(JsonVal::Null)
    ));
    let tree = json_obj_get(&report, "source_tree_hash")
        .and_then(json_str)
        .unwrap();
    assert!(tree.starts_with("sha256:"), "{tree}");
}

#[test]
fn dry_run_out_dir_is_reproducible() {
    let a = package("repro-a");
    let b = package("repro-b");
    // Different mtimes and permissions in the second working copy.
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
    for rel in ["trout.toml", "src/lib.tr", "README.md"] {
        fs::OpenOptions::new()
            .write(true)
            .open(b.join(rel))
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(b.join("LICENSE"), fs::Permissions::from_mode(0o600)).unwrap();
    }
    let out_a = a.parent().unwrap().join("dist");
    let out_b = b.parent().unwrap().join("dist");
    let ra = publish(&a, &["--dry-run", "--out", out_a.to_str().unwrap()]);
    let rb = publish(&b, &["--dry-run", "--out", out_b.to_str().unwrap()]);

    let tar = "pub-demo-0.1.0.tar";
    let ta = fs::read(out_a.join(tar)).unwrap();
    assert_eq!(ta, fs::read(out_b.join(tar)).unwrap());
    assert!(out_a.join("report.json").is_file());
    assert!(out_b.join("report.json").is_file());

    let record = "pub-demo-0.1.0.record.json";
    if skip_without_cvc5("dry_run_out_dir_is_reproducible (record part)") {
        assert!(!out_a.join(record).exists(), "no record when gates fail");
        return;
    }
    assert!(ra.status.success(), "{}", stderr(&ra));
    assert!(rb.status.success(), "{}", stderr(&rb));
    let rec_a = fs::read(out_a.join(record)).unwrap();
    assert_eq!(rec_a, fs::read(out_b.join(record)).unwrap());
    let digest = trout_kernel::sha256_hex(&ta);
    assert!(
        String::from_utf8(rec_a).unwrap().contains(&digest),
        "record names the archive digest"
    );
}

#[test]
fn failing_test_gate_fails_dry_run() {
    let dir = package("failing-test");
    let src = fs::read_to_string(dir.join("src/lib.tr")).unwrap();
    fs::write(
        dir.join("src/lib.tr"),
        src.replace("assert(add(1, 2) == 3)", "assert(add(1, 2) == 4)"),
    )
    .unwrap();
    let out = publish(&dir, &["--dry-run", "--json"]);
    assert_eq!(out.status.code(), Some(1), "{}", stdout(&out));
    let report = json_of(&out);
    assert_eq!(gate(&report, "test"), Some(false));
    assert_eq!(gate(&report, "fmt"), Some(true));
    assert_eq!(gate(&report, "check"), Some(true));
}

#[test]
fn publish_without_dry_run_explains() {
    let dir = package("no-dry-run");
    let out = publish(&dir, &[]);
    assert_eq!(out.status.code(), Some(2));
    let all = format!("{}{}", stdout(&out), stderr(&out));
    assert!(
        all.contains(
            "Publishing happens in CI: push a tag v0.1.0. See trout publish --init-workflow."
        ),
        "{all}"
    );
    assert!(!dir.join("dist").exists());
}

#[test]
fn registry_dependency_needs_33() {
    let dir = package("registry-dep");
    let manifest = fs::read_to_string(dir.join("trout.toml")).unwrap();
    fs::write(
        dir.join("trout.toml"),
        format!("{manifest}\n[dependencies]\ntrout-json = {{ version = \"^1.0.0\" }}\n"),
    )
    .unwrap();
    let out = publish(&dir, &["--dry-run", "--json"]);
    assert_eq!(out.status.code(), Some(1), "{}", stdout(&out));
    let report = json_of(&out);
    assert_eq!(gate(&report, "check"), Some(false));
    assert!(
        stdout(&out).contains("requires registry resolution (#33)"),
        "{}",
        stdout(&out)
    );
    let deps = json_obj_get(&report, "dependencies").unwrap();
    let JsonVal::Array(deps) = deps else {
        panic!("dependencies is not an array")
    };
    assert_eq!(deps.len(), 1);
    assert_eq!(
        json_obj_get(&deps[0], "name").and_then(json_str),
        Some("trout-json")
    );

    let text = publish(&dir, &["--dry-run"]);
    assert_eq!(text.status.code(), Some(1));
    assert!(
        format!("{}{}", stdout(&text), stderr(&text))
            .contains("requires registry resolution (#33)")
    );
}

#[test]
fn version_prints_toolchain_string() {
    let out = Command::new(trout_bin()).arg("--version").output().unwrap();
    let text = stdout(&out);
    let expected = format!("trout {}+", env!("CARGO_PKG_VERSION"));
    assert!(text.trim().starts_with(&expected), "{text}");
}
