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
fn version_prints_toolchain_string() {
    let out = Command::new(trout_bin()).arg("--version").output().unwrap();
    let text = stdout(&out);
    let expected = format!("trout {}+", env!("CARGO_PKG_VERSION"));
    assert!(text.trim().starts_with(&expected), "{text}");
}

/// A standalone package in a fresh directory with the given manifest tail and `src/lib.tr`.
fn package_with(label: &str, manifest_tail: &str, lib: &str) -> PathBuf {
    let dir = scratch(label).join("trust-demo");
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("trout.toml"),
        format!(
            "[package]\nname = \"trust-demo\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n{manifest_tail}"
        ),
    )
    .unwrap();
    fs::write(dir.join("src/lib.tr"), lib).unwrap();
    dir
}

const UNVERIFIED_LIB: &str = "@unverified
pub fn raw(x: i64) -> i64 {
    x
}

pub fn add(a: i64, b: i64) -> i64 {
    a + b
}

@test
fn noisy() ! IO {
    assert(add(1, 2) == 3)
}
";

fn int_field(v: &JsonVal, key: &str) -> i128 {
    match json_obj_get(v, key) {
        Some(JsonVal::Int(n)) => *n,
        other => panic!("`{key}` is not an integer: {other:?}"),
    }
}

#[test]
fn trusted_extern_is_listed_as_ffi() {
    if skip_without_cvc5("trusted_extern_is_listed_as_ffi") {
        return;
    }
    let dir = package_with(
        "trusted-extern",
        "\n[trust]\npackages = [\"trust-demo\"]\n",
        "trusted extern \"C\" {
    fn native_hook(x: i64) -> i64 ! FFI
      req x >= 0
      ens ret >= 0
}

pub fn add(a: i64, b: i64) -> i64 {
    a + b
}
",
    );
    let out = publish(&dir, &["--dry-run", "--json"]);
    let report = json_of(&out);
    assert_eq!(gate(&report, "fmt"), Some(true), "{}", stdout(&out));
    assert_eq!(gate(&report, "check"), Some(true), "{}", stdout(&out));
    assert_eq!(gate(&report, "verify"), Some(true), "{}", stdout(&out));
    let Some(JsonVal::Array(ffi)) = json_obj_get(&report, "ffi") else {
        panic!("no ffi list: {}", stdout(&out))
    };
    assert!(
        ffi.iter().any(|f| json_str(f) == Some("native_hook")),
        "{}",
        stdout(&out)
    );
    let counts = json_obj_get(&report, "proof_counts").unwrap();
    assert!(int_field(counts, "trusted_exemptions") >= 1);
    assert!(
        int_field(counts, "proved") + int_field(counts, "trusted_exemptions")
            <= int_field(counts, "obligations")
    );
}

#[test]
fn unverified_function_counts_as_trusted_exemption() {
    if skip_without_cvc5("unverified_function_counts_as_trusted_exemption") {
        return;
    }
    let dir = package_with("unverified", "", UNVERIFIED_LIB);
    let dist = dir.parent().unwrap().join("dist");
    let out = publish(&dir, &["--dry-run", "--out", dist.to_str().unwrap()]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let bytes = fs::read(dist.join("trust-demo-0.1.0.record.json")).unwrap();
    let record = trout_registry::model::ReleaseRecord::parse(&bytes).expect("record parses");
    let c = &record.proof_counts;
    assert!(c.trusted_exemptions >= 1, "{c:?}");
    assert!(c.proved + c.trusted_exemptions <= c.obligations, "{c:?}");
    assert_eq!(record.unverified, vec!["raw".to_string()]);
}

#[test]
fn test_only_effects_are_not_published() {
    if skip_without_cvc5("test_only_effects_are_not_published") {
        return;
    }
    let dir = package_with("test-effects", "", UNVERIFIED_LIB);
    let out = publish(&dir, &["--dry-run", "--json"]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let report = json_of(&out);
    let Some(JsonVal::Array(effects)) = json_obj_get(&report, "effects") else {
        panic!("no effects list: {}", stdout(&out))
    };
    assert!(
        !effects.iter().any(|e| json_str(e) == Some("IO")),
        "`IO` is used only by a @test function: {}",
        stdout(&out)
    );
    assert!(effects.is_empty(), "{}", stdout(&out));
}

/// `src/extra.tr` ships (every `.tr` file does) but nothing imports it, so the checker
/// never loads it.
fn add_unreachable(dir: &Path, src: &str) {
    fs::write(dir.join("src/extra.tr"), src).unwrap();
}

#[test]
fn unreachable_test_file_does_not_refuse() {
    if skip_without_cvc5("unreachable_test_file_does_not_refuse") {
        return;
    }
    let dir = package_with("unreachable-test", "", UNVERIFIED_LIB);
    add_unreachable(&dir, "@test\nfn orphan() ! Net {\n    assert(1 == 1)\n}\n");
    let out = publish(&dir, &["--dry-run", "--json"]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let report = json_of(&out);
    let Some(JsonVal::Array(files)) = json_obj_get(&report, "files") else {
        panic!("no files list")
    };
    assert!(
        files
            .iter()
            .any(|f| json_obj_get(f, "path").and_then(json_str) == Some("src/extra.tr")),
        "the unreachable file still ships: {}",
        stdout(&out)
    );
    let Some(JsonVal::Array(effects)) = json_obj_get(&report, "effects") else {
        panic!("no effects list: {}", stdout(&out))
    };
    assert!(effects.is_empty(), "{}", stdout(&out));
}

#[test]
fn test_name_collision_fails_summary() {
    if skip_without_cvc5("test_name_collision_fails_summary") {
        return;
    }
    let dir = package_with(
        "test-collision",
        "",
        &format!("{UNVERIFIED_LIB}\npub fn probe() -> i64 ! IO {{\n    1\n}}\n"),
    );
    add_unreachable(&dir, "@test\nfn probe() {\n    assert(1 == 1)\n}\n");
    let out = publish(&dir, &["--dry-run", "--json"]);
    assert_eq!(out.status.code(), Some(1), "{}", stdout(&out));
    let report = json_of(&out);
    assert_eq!(gate(&report, "verify"), Some(false));
    assert!(matches!(
        json_obj_get(&report, "record"),
        Some(JsonVal::Null)
    ));
    let text = stdout(&out);
    assert!(
        text.contains("a test function shares its name with another function")
            && text.contains("`probe` in src/extra.tr (@test), src/lib.tr"),
        "{text}"
    );
}

/// Two types with a method `run` each, only one using `Net`, and an `@unverified` method.
/// Two methods named `run`, on two types: receiver methods, since receiverless functions
/// of one name share lowering's key and are refused (`E0319`).
const IMPLS_LIB: &str = r#"pub struct Quiet {
    x: i64,
}

pub struct Loud {
    x: i64,
}

impl Quiet {
    pub fn run(self) -> i64 {
        self.x
    }
}

impl Loud {
    pub fn run(self) -> i64 ! Net {
        self.x
    }

    @unverified
    pub fn bump(l: Loud) -> i64 {
        l.x + 1
    }
}

pub fn add(a: i64, b: i64) -> i64 {
    a + b
}

@test
fn adds() {
    assert(add(1, 2) == 3)
}
"#;

#[test]
fn methods_sharing_a_name_both_contribute_effects() {
    if skip_without_cvc5("methods_sharing_a_name_both_contribute_effects") {
        return;
    }
    let dir = package_with("impl-effects", "", IMPLS_LIB);
    let out = publish(&dir, &["--dry-run", "--json"]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let report = json_of(&out);
    let Some(JsonVal::Array(effects)) = json_obj_get(&report, "effects") else {
        panic!("no effects list: {}", stdout(&out))
    };
    let effects: Vec<&str> = effects.iter().filter_map(json_str).collect();
    assert_eq!(effects, vec!["Net"], "{}", stdout(&out));
}

#[test]
fn own_unverified_method_is_listed_and_exempted() {
    if skip_without_cvc5("own_unverified_method_is_listed_and_exempted") {
        return;
    }
    let dir = package_with("impl-unverified", "", IMPLS_LIB);
    let dist = dir.parent().unwrap().join("dist");
    let out = publish(&dir, &["--dry-run", "--out", dist.to_str().unwrap()]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let bytes = fs::read(dist.join("trust-demo-0.1.0.record.json")).unwrap();
    let record = trout_registry::model::ReleaseRecord::parse(&bytes).expect("record parses");
    assert_eq!(record.unverified, vec!["Loud::bump".to_string()]);
    assert_eq!(record.proof_counts.trusted_exemptions, 1);
    assert!(
        record.proof_counts.proved + record.proof_counts.trusted_exemptions
            <= record.proof_counts.obligations
    );
}

/// A standalone package is resolved without package linking, so a `pkg__`-named extern is
/// legal there (linked workspaces refuse it in `link_packages`). Its trust entry is still
/// this package's own and must be counted: ownership comes from the checker, not the name.
#[test]
fn own_extern_with_package_like_name_is_counted() {
    if skip_without_cvc5("own_extern_with_package_like_name_is_counted") {
        return;
    }
    let dir = package_with(
        "package-like-extern",
        "\n[trust]\npackages = [\"trust-demo\"]\n",
        "trusted extern \"C\" {\n    fn pkg__x__y() -> i64 ! FFI\n}\n\npub fn add(a: i64, b: i64) -> i64 {\n    a + b\n}\n",
    );
    let out = publish(&dir, &["--dry-run", "--json"]);
    let report = json_of(&out);
    assert_eq!(gate(&report, "verify"), Some(true), "{}", stdout(&out));
    let Some(JsonVal::Array(ffi)) = json_obj_get(&report, "ffi") else {
        panic!("no ffi list: {}", stdout(&out))
    };
    assert!(
        ffi.iter().any(|f| json_str(f) == Some("pkg__x__y")),
        "{}",
        stdout(&out)
    );
    let counts = json_obj_get(&report, "proof_counts").unwrap();
    assert_eq!(int_field(counts, "trusted_exemptions"), 1);
    let Some(JsonVal::Array(effects)) = json_obj_get(&report, "effects") else {
        panic!("no effects list")
    };
    assert!(effects.iter().any(|e| json_str(e) == Some("FFI")));
}

const NON_AMBIENT_LIB: &str = "pub fn fill(mut p: @stack) -> i64 ! Alloc(p) {
    0
}

pub fn apply[!E](x: i64, f: fn(i64) -> i64 ! E) -> i64 ! E {
    f(x)
}

pub fn ping(x: i64) -> i64 ! Net {
    x
}

pub fn add(a: i64, b: i64) -> i64 {
    a + b
}

@test
fn adds() {
    assert(add(1, 2) == 3)
}
";

/// `Alloc(p)` and effect variables are declared effects but not ambient ones. The registry
/// accepts only ambient names in `effects`, so they must not reach the record.
#[test]
fn non_ambient_effects_are_not_published() {
    if skip_without_cvc5("non_ambient_effects_are_not_published") {
        return;
    }
    let dir = package_with("non-ambient-effects", "", NON_AMBIENT_LIB);
    let dist = dir.parent().unwrap().join("dist");
    let out = publish(&dir, &["--dry-run", "--out", dist.to_str().unwrap()]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let bytes = fs::read(dist.join("trust-demo-0.1.0.record.json")).unwrap();
    let record = trout_registry::model::ReleaseRecord::parse(&bytes).expect("record parses");
    assert_eq!(record.effects, vec!["Net".to_string()]);
    assert!(
        record
            .effects
            .iter()
            .all(|e| trout_check::manifest::TroutManifest::is_ambient_effect(e))
    );
}

fn registry(dir: &Path, args: &[&str]) -> Output {
    Command::new(trout_bin())
        .arg("registry")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run trout registry")
}

/// Runs `trout registry keygen` and returns the printed public key.
fn keygen(dir: &Path, file: &str) -> String {
    let out = registry(dir, &["keygen", "--out", file]);
    assert!(out.status.success(), "keygen failed: {}", stderr(&out));
    let text = stdout(&out);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines.len(),
        2,
        "keygen prints only the public key and key id:\n{text}"
    );
    assert!(lines[1].starts_with("key id: ") && lines[1].len() == "key id: ".len() + 64);
    let seed = fs::read_to_string(dir.join(file)).unwrap();
    let seed = seed.trim_end().trim_start_matches("trout-ed25519-seed:");
    assert!(seed.len() == 44, "unexpected key file format");
    assert!(!text.contains(seed) && !stderr(&out).contains(seed));
    lines[0]
        .strip_prefix("public key: ")
        .expect("public key line")
        .to_string()
}

fn root_policy(version: u64, root_keys: &[&str], index_key: &str) -> String {
    let keys = root_keys
        .iter()
        .map(|k| format!("\"{k}\""))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        r#"{{
  "registry_id": "trout:cli-test",
  "version": {version},
  "expires": "2027-12-31T00:00:00Z",
  "root_keys": {{ "threshold": 2, "keys": [{keys}] }},
  "index_keys": {{ "threshold": 1, "keys": ["{index_key}"] }},
  "sigstore": {{ "fulcio_certs": [], "rekor_logs": [], "oidc_issuers": [] }},
  "owners": {{}},
  "reserved": ["std"],
  "revoked": []
}}
"#
    )
}

#[test]
fn registry_keygen_and_root_signing() {
    let dir = scratch("registry");
    let pubs: Vec<String> = ["r1.key", "r2.key", "r3.key"]
        .iter()
        .map(|f| keygen(&dir, f))
        .collect();
    let index = keygen(&dir, "index.key");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(dir.join("r1.key"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    // A second keygen to the same path fails and leaves the key alone.
    let before = fs::read(dir.join("r1.key")).unwrap();
    let again = registry(&dir, &["keygen", "--out", "r1.key"]);
    assert!(!again.status.success());
    assert!(
        stderr(&again).contains("already exists"),
        "{}",
        stderr(&again)
    );
    assert_eq!(fs::read(dir.join("r1.key")).unwrap(), before);

    let refs: Vec<&str> = pubs.iter().map(String::as_str).collect();
    fs::write(dir.join("policy.json"), root_policy(1, &refs, &index)).unwrap();
    let new = registry(
        &dir,
        &[
            "root",
            "new",
            "--policy",
            "policy.json",
            "--out",
            "1.root.json",
        ],
    );
    assert!(new.status.success(), "root new: {}", stderr(&new));
    let doc = fs::read_to_string(dir.join("1.root.json")).unwrap();
    assert!(doc.starts_with("{\"expires\":") && doc.contains("\"type\":\"trout.root.v1\""));
    // A second `root new` to the same path is refused and leaves the root alone.
    fs::write(dir.join("other.json"), root_policy(1, &refs[..2], &index)).unwrap();
    let again = registry(
        &dir,
        &[
            "root",
            "new",
            "--policy",
            "other.json",
            "--out",
            "1.root.json",
        ],
    );
    assert!(!again.status.success());
    assert!(
        stderr(&again).contains("already exists"),
        "{}",
        stderr(&again)
    );
    assert_eq!(fs::read_to_string(dir.join("1.root.json")).unwrap(), doc);

    // Unsigned, then 1 of 3 (threshold 2): refused as a root error.
    let check = |args: &[&str]| registry(&dir, &[&["root", "check"][..], args].concat());
    assert!(!check(&["--root", "1.root.json"]).status.success());
    let sign =
        |key: &str, root: &str| registry(&dir, &["root", "sign", "--root", root, "--key", key]);
    let s1 = sign("r1.key", "1.root.json");
    assert!(s1.status.success(), "root sign: {}", stderr(&s1));
    let c1 = check(&["--root", "1.root.json"]);
    assert!(!c1.status.success());
    assert!(stderr(&c1).contains("E0506"), "{}", stderr(&c1));
    let s2 = sign("r3.key", "1.root.json");
    assert!(s2.status.success(), "root sign: {}", stderr(&s2));
    let c2 = check(&["--root", "1.root.json"]);
    assert!(c2.status.success(), "root check: {}", stderr(&c2));
    assert!(stdout(&c2).contains("root 1"), "{}", stdout(&c2));

    // A key file readable by others is refused, without printing the key.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir.join("r2.key"), fs::Permissions::from_mode(0o644)).unwrap();
        let open = sign("r2.key", "1.root.json");
        assert!(!open.status.success());
        assert!(stderr(&open).contains("chmod 600"), "{}", stderr(&open));
        fs::set_permissions(dir.join("r2.key"), fs::Permissions::from_mode(0o600)).unwrap();
    }

    // Root 2 rotates out r1 for a new key: it needs 2 of the old and 2 of the new keys.
    let r4 = keygen(&dir, "r4.key");
    let next = [refs[1], refs[2], r4.as_str()];
    fs::write(dir.join("policy2.json"), root_policy(2, &next, &index)).unwrap();
    assert!(
        registry(
            &dir,
            &[
                "root",
                "new",
                "--policy",
                "policy2.json",
                "--out",
                "2.root.json"
            ]
        )
        .status
        .success()
    );
    for key in ["r2.key", "r4.key"] {
        assert!(sign(key, "2.root.json").status.success());
    }
    let rotated = ["--root", "2.root.json", "--prev", "1.root.json"];
    assert!(check(&["--root", "2.root.json"]).status.success());
    let partial = check(&rotated);
    assert!(!partial.status.success());
    assert!(stderr(&partial).contains("E0506"), "{}", stderr(&partial));
    assert!(sign("r1.key", "2.root.json").status.success());
    let ok = check(&rotated);
    assert!(ok.status.success(), "root check --prev: {}", stderr(&ok));
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn root_sign_drops_stale_signatures() {
    let dir = scratch("stale-sig");
    let pubs: Vec<String> = ["a.key", "b.key"].iter().map(|f| keygen(&dir, f)).collect();
    let refs: Vec<&str> = pubs.iter().map(String::as_str).collect();
    let new_root = |policy: &str| {
        let out = registry(
            &dir,
            &["root", "new", "--policy", policy, "--out", "1.root.json"],
        );
        assert!(out.status.success(), "root new: {}", stderr(&out));
    };
    let sign = |key: &str| {
        let out = registry(
            &dir,
            &["root", "sign", "--root", "1.root.json", "--key", key],
        );
        assert!(out.status.success(), "root sign: {}", stderr(&out));
        out
    };
    fs::write(dir.join("p1.json"), root_policy(1, &refs, refs[0])).unwrap();
    new_root("p1.json");
    let first = sign("a.key");
    assert!(!stdout(&first).contains("dropped"), "{}", stdout(&first));
    let a_id = stdout(&first)
        .split("key id ")
        .nth(1)
        .and_then(|t| t.split_whitespace().next())
        .unwrap()
        .to_string();

    // The draft changes; a's signature over the old bytes is now stale.
    fs::remove_file(dir.join("1.root.json")).unwrap();
    fs::write(dir.join("p2.json"), root_policy(1, &refs, refs[1])).unwrap();
    new_root("p2.json");
    let second = sign("b.key");
    let text = stdout(&second);
    assert!(
        text.contains(&format!("dropped stale signature by key id {a_id}")),
        "{text}"
    );
    assert!(text.contains("(1 of this root's keys signed"), "{text}");
    let sig = fs::read_to_string(dir.join("1.root.json.sig")).unwrap();
    assert!(
        !sig.contains(&a_id) && sig.matches("\"keyid\"").count() == 1,
        "{sig}"
    );
    // Re-signing with a restores the threshold.
    sign("a.key");
    let check = registry(&dir, &["root", "check", "--root", "1.root.json"]);
    assert!(check.status.success(), "root check: {}", stderr(&check));
    fs::remove_dir_all(&dir).unwrap();
}

/// The whole bootstrap of a new feed through the binary: keys, a signed root, the root
/// copied into the feed, then `registry init` writes the first `registry.json`.
#[test]
fn registry_init_bootstraps_a_feed() {
    let dir = scratch("registry-init");
    let pubs: Vec<String> = ["r1.key", "r2.key", "r3.key"]
        .iter()
        .map(|f| keygen(&dir, f))
        .collect();
    let index = keygen(&dir, "index.key");
    let refs: Vec<&str> = pubs.iter().map(String::as_str).collect();
    fs::write(dir.join("policy.json"), root_policy(1, &refs, &index)).unwrap();
    let ok = |out: Output, what: &str| {
        assert!(out.status.success(), "{what}: {}", stderr(&out));
        out
    };
    ok(
        registry(
            &dir,
            &[
                "root",
                "new",
                "--policy",
                "policy.json",
                "--out",
                "1.root.json",
            ],
        ),
        "root new",
    );
    for key in ["r1.key", "r3.key"] {
        ok(
            registry(
                &dir,
                &["root", "sign", "--root", "1.root.json", "--key", key],
            ),
            "root sign",
        );
    }
    ok(
        registry(&dir, &["root", "check", "--root", "1.root.json"]),
        "root check",
    );
    fs::create_dir_all(dir.join("feed/root")).unwrap();
    for name in ["1.root.json", "1.root.json.sig"] {
        fs::copy(dir.join(name), dir.join("feed/root").join(name)).unwrap();
    }
    let init = |key: &str| registry(&dir, &["init", "--feed", "feed", "--key", key]);
    let no_registry = |what: &str| {
        assert!(!dir.join("feed/registry.json").exists(), "{what}");
        assert!(!dir.join("feed/registry.json.sig").exists(), "{what}");
    };

    // A key file readable by others is refused, without printing the key.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir.join("index.key"), fs::Permissions::from_mode(0o644)).unwrap();
        let open = init("index.key");
        assert!(!open.status.success());
        assert!(stderr(&open).contains("chmod 600"), "{}", stderr(&open));
        no_registry("key mode");
        fs::set_permissions(dir.join("index.key"), fs::Permissions::from_mode(0o600)).unwrap();
    }
    // A root key is not the index key.
    let wrong = init("r1.key");
    assert!(!wrong.status.success());
    assert!(stderr(&wrong).contains("E0521"), "{}", stderr(&wrong));
    no_registry("wrong key");

    let out = ok(init("index.key"), "registry init");
    let text = stdout(&out);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert_eq!(lines[0], "1", "{text}");
    let digest = lines[1].strip_prefix("feed-digest sha256:").expect(&text);
    assert!(
        digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()),
        "{text}"
    );
    let seed = fs::read_to_string(dir.join("index.key")).unwrap();
    let seed = seed.trim_end().trim_start_matches("trout-ed25519-seed:");
    assert!(!text.contains(seed) && !stderr(&out).contains(seed));
    assert!(!dir.join(".feed-lock").exists());

    // `registry generation` reads back exactly what init printed.
    let generation = ok(
        registry(&dir, &["generation", "--feed", "feed"]),
        "registry generation",
    );
    assert_eq!(stdout(&generation), text);

    // A second init is refused and leaves the feed alone.
    let before = fs::read(dir.join("feed/registry.json")).unwrap();
    let again = init("index.key");
    assert!(!again.status.success());
    assert!(stderr(&again).contains("E0520"), "{}", stderr(&again));
    assert!(stderr(&again).contains("apply"), "{}", stderr(&again));
    assert_eq!(fs::read(dir.join("feed/registry.json")).unwrap(), before);

    // Usage errors.
    let missing = registry(&dir, &["init", "--feed", "feed"]);
    assert!(!missing.status.success());
    assert!(
        stderr(&missing).contains("requires `--key`"),
        "{}",
        stderr(&missing)
    );
    fs::remove_dir_all(&dir).unwrap();
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run git");
    assert!(out.status.success(), "git {args:?}: {}", stderr(&out));
}

fn template() -> String {
    fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("templates/publish.yml"))
        .expect("read the workflow template")
}

const ISSUER_LINE: &str = "https://token.actions.githubusercontent.com";

#[test]
fn init_workflow_writes_template_once() {
    let dir = package("init-workflow");
    git(&dir, &["init", "-q"]);
    git(
        &dir,
        &[
            "remote",
            "add",
            "origin",
            "git@github.com:petal-labs/pub-demo.git",
        ],
    );
    let out = publish(&dir, &["--init-workflow"]);
    let text = stdout(&out);
    assert!(out.status.success(), "{text}\n{}", stderr(&out));
    let workflow = dir.join(".github/workflows/publish.yml");
    assert_eq!(fs::read_to_string(&workflow).unwrap(), template());
    assert!(
        text.contains(
            "https://github.com/petal-labs/pub-demo/.github/workflows/publish.yml@refs/tags/v*"
        ),
        "{text}"
    );
    assert!(text.contains(ISSUER_LINE), "{text}");
    assert!(!text.contains("<owner>"), "{text}");
    assert!(
        text.contains("workflow path you register with trout-index must be this file's path"),
        "{text}"
    );
    assert!(
        template().contains("The workflow path registered with trout-index must match"),
        "template header"
    );

    // A second run refuses to overwrite, even an edited file.
    fs::write(&workflow, "edited\n").unwrap();
    let again = publish(&dir, &["--init-workflow"]);
    assert!(!again.status.success());
    assert!(
        stderr(&again).contains("already exists"),
        "{}",
        stderr(&again)
    );
    assert_eq!(fs::read_to_string(&workflow).unwrap(), "edited\n");

    // An https remote gives the same identity.
    let https = package("init-workflow-https");
    git(&https, &["init", "-q"]);
    git(
        &https,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/petal-labs/pub-demo.git",
        ],
    );
    let out = publish(&https, &["--init-workflow"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stdout(&out).contains(
            "https://github.com/petal-labs/pub-demo/.github/workflows/publish.yml@refs/tags/v*"
        ),
        "{}",
        stdout(&out)
    );

    // Without a GitHub remote the file is still written; the identity has placeholders.
    let bare = package("init-workflow-bare");
    let out = publish(&bare, &["--init-workflow"]);
    let text = stdout(&out);
    assert!(out.status.success(), "{text}\n{}", stderr(&out));
    assert_eq!(
        fs::read_to_string(bare.join(".github/workflows/publish.yml")).unwrap(),
        template()
    );
    assert!(
        text.contains(
            "https://github.com/<owner>/<repo>/.github/workflows/publish.yml@refs/tags/v*"
        ),
        "{text}"
    );
    assert!(text.contains(ISSUER_LINE), "{text}");
    assert!(
        format!("{text}{}", stderr(&out)).contains("git remote get-url origin"),
        "{text}"
    );
}

/// A git repository at `scratch/<label>/repo` whose package sits in `repo/pkgs/pub-demo`.
fn package_in_subdir(label: &str) -> (PathBuf, PathBuf) {
    let repo = scratch(label).join("repo");
    let pkg = repo.join("pkgs/pub-demo");
    copy_tree(&fixture_dir(), &pkg);
    git(&repo, &["init", "-q"]);
    (repo, pkg)
}

#[test]
fn init_workflow_refuses_a_package_below_the_repository_root() {
    let (repo, pkg) = package_in_subdir("init-subdir");
    let out = publish(&pkg, &["--init-workflow"]);
    assert!(!out.status.success(), "{}", stdout(&out));
    let err = stderr(&out);
    assert!(err.contains("repository root"), "{err}");
    assert!(!pkg.join(".github").exists() && !repo.join(".github").exists());

    // The same package named through `--manifest` from the repository root.
    let out = publish(
        &repo,
        &["--init-workflow", "--manifest", "pkgs/pub-demo/trout.toml"],
    );
    assert!(!out.status.success(), "{}", stdout(&out));
    assert!(stderr(&out).contains("repository root"), "{}", stderr(&out));
    assert!(!pkg.join(".github").exists() && !repo.join(".github").exists());

    // At the repository root it writes the workflow.
    let root = package("init-at-root");
    git(&root, &["init", "-q"]);
    let out = publish(&root, &["--init-workflow"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(root.join(".github/workflows/publish.yml").is_file());
}

#[test]
fn yank_refuses_a_package_below_the_repository_root() {
    let (_repo, pkg) = package_in_subdir("yank-subdir");
    let out = publish(&pkg, &["--yank", "0.1.0", "--reason", "broken"]);
    assert!(!out.status.success(), "{}", stdout(&out));
    assert!(stderr(&out).contains("repository root"), "{}", stderr(&out));
    assert!(!pkg.join(".trout").exists());
    let out = publish(&pkg, &["--unyank", "0.1.0"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("repository root"), "{}", stderr(&out));

    // A workspace member is refused too, even when the workspace is the repository root.
    let ws = scratch("yank-workspace").join("ws");
    copy_tree(&fixture_dir(), &ws.join("pub-demo"));
    fs::write(
        ws.join("trout.toml"),
        "[workspace]\nmembers = [\"pub-demo\"]\n",
    )
    .unwrap();
    git(&ws, &["init", "-q"]);
    let out = publish(
        &ws,
        &["-p", "pub-demo", "--yank", "0.1.0", "--reason", "broken"],
    );
    assert!(!out.status.success(), "{}", stdout(&out));
    assert!(stderr(&out).contains("repository root"), "{}", stderr(&out));
    assert!(!ws.join("pub-demo/.trout").exists() && !ws.join(".trout").exists());
    let out = publish(&ws.join("pub-demo"), &["--init-workflow"]);
    assert!(!out.status.success(), "{}", stdout(&out));
    assert!(stderr(&out).contains("repository root"), "{}", stderr(&out));
    assert!(!ws.join("pub-demo/.github").exists());

    // A package at the repository root, and one outside any repository, can yank.
    let root = package("yank-at-root");
    git(&root, &["init", "-q"]);
    let out = publish(&root, &["--yank", "0.1.0", "--reason", "broken"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(yanks(&root).contains("version = \"0.1.0\""));
}

fn yanks(dir: &Path) -> String {
    fs::read_to_string(dir.join(".trout/yanks.toml")).unwrap()
}

#[test]
fn yank_file_roundtrip_and_unyank() {
    let dir = package("yank");
    let out = publish(
        &dir,
        &["--yank", "0.10.0", "--reason", "says \"hi\" \\ bye"],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("git add .trout/yanks.toml"), "{text}");
    assert!(text.contains("git push"), "{text}");
    let out = publish(&dir, &["--yank", "0.9.0", "--reason", "broken build"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        yanks(&dir),
        "[[yanked]]\nversion = \"0.9.0\"\nreason = \"broken build\"\n\n\
         [[yanked]]\nversion = \"0.10.0\"\nreason = \"says \\\"hi\\\" \\\\ bye\"\n"
    );
    // Yanking again replaces the reason; the file keeps one entry per version.
    let out = publish(&dir, &["--yank", "0.9.0", "--reason", "wrong output"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(yanks(&dir).contains("reason = \"wrong output\""));
    assert_eq!(yanks(&dir).matches("[[yanked]]").count(), 2);

    let out = publish(&dir, &["--unyank", "0.10.0"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("git add .trout/yanks.toml"));
    assert_eq!(
        yanks(&dir),
        "[[yanked]]\nversion = \"0.9.0\"\nreason = \"wrong output\"\n"
    );
    let missing = publish(&dir, &["--unyank", "0.10.0"]);
    assert!(!missing.status.success());
    assert!(stderr(&missing).contains("0.10.0"), "{}", stderr(&missing));
    assert_eq!(
        yanks(&dir),
        "[[yanked]]\nversion = \"0.9.0\"\nreason = \"wrong output\"\n"
    );
    let out = publish(&dir, &["--unyank", "0.9.0"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(yanks(&dir), "");

    // A hand-edited file with comments is read; a malformed one is refused untouched.
    fs::write(
        dir.join(".trout/yanks.toml"),
        "# yanks\n[[yanked]]\nreason = 'literal'  # why\nversion = \"1.0.0\"\n",
    )
    .unwrap();
    let out = publish(&dir, &["--yank", "0.1.0", "--reason", "r"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        yanks(&dir),
        "[[yanked]]\nversion = \"0.1.0\"\nreason = \"r\"\n\n\
         [[yanked]]\nversion = \"1.0.0\"\nreason = \"literal\"\n"
    );
    fs::write(dir.join(".trout/yanks.toml"), "[[yanked]]\nversion = 1\n").unwrap();
    let out = publish(&dir, &["--unyank", "0.1.0"]);
    assert!(!out.status.success());
    assert_eq!(yanks(&dir), "[[yanked]]\nversion = 1\n");
}

#[test]
fn yank_rejects_unknown_version_format() {
    let dir = package("yank-bad");
    let long = "x".repeat(201);
    for args in [
        vec!["--yank", "v0.1.0", "--reason", "r"],
        vec!["--yank", "0.1", "--reason", "r"],
        vec!["--yank", "01.0.0", "--reason", "r"],
        vec!["--yank", "0.1.0+build", "--reason", "r"],
        vec!["--yank", "0.1.0"],
        vec!["--yank", "0.1.0", "--reason", ""],
        vec!["--yank", "0.1.0", "--reason", "  "],
        vec!["--yank", "0.1.0", "--reason", "two\nlines"],
        vec!["--yank", "0.1.0", "--reason", &long],
        vec!["--unyank", "latest"],
        vec!["--unyank", "0.1.0", "--reason", "r"],
        vec!["--yank", "0.1.0", "--reason", "r", "--unyank", "0.1.0"],
        vec!["--yank", "0.1.0", "--reason", "r", "--dry-run"],
        vec!["--init-workflow", "--dry-run"],
    ] {
        let out = publish(&dir, &args);
        assert!(!out.status.success(), "{args:?} succeeded");
        assert!(!stderr(&out).is_empty(), "{args:?}");
        assert!(!dir.join(".trout").exists(), "{args:?} wrote a file");
        assert!(!dir.join(".github").exists(), "{args:?} wrote a file");
    }
    // Exactly 200 characters is accepted.
    let ok = "y".repeat(200);
    let out = publish(&dir, &["--yank", "0.1.0-rc.1", "--reason", &ok]);
    assert!(out.status.success(), "{}", stderr(&out));
}

#[test]
fn init_workflow_never_prints_the_remote_url() {
    let dir = package("init-workflow-secret");
    git(&dir, &["init", "-q"]);
    git(
        &dir,
        &[
            "remote",
            "add",
            "origin",
            "https://user:secret@gitlab.com/o/r.git",
        ],
    );
    let out = publish(&dir, &["--init-workflow"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let all = format!("{}{}", stdout(&out), stderr(&out));
    assert!(!all.contains("secret"), "{all}");
    assert!(!all.contains("gitlab.com"), "{all}");
    assert!(all.contains("<owner>/<repo>"), "{all}");
}

#[test]
fn stage_only_matches_dry_run_archive() {
    let dir = package("stage-only");
    // A failing test proves no gate (and no package code) runs.
    fs::write(
        dir.join("src/lib.tr"),
        format!(
            "{}\n@test\nfn always_fails() {{\n    assert(1 == 2)\n}}\n",
            fs::read_to_string(dir.join("src/lib.tr")).unwrap()
        ),
    )
    .unwrap();
    let staged = dir.parent().unwrap().join("staged");
    let out = publish(
        &dir,
        &["--stage-only", "--json", "--out", staged.to_str().unwrap()],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let report = json_of(&out);
    let archive = json_obj_get(&report, "archive").expect("archive");
    let sha = json_obj_get(archive, "sha256")
        .and_then(json_str)
        .unwrap()
        .to_string();
    let names: Vec<String> = fs::read_dir(&staged)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["pub-demo-0.1.0.tar".to_string()]);
    let text = publish(&dir, &["--stage-only", "--out", staged.to_str().unwrap()]);
    assert!(text.status.success(), "{}", stderr(&text));
    assert!(stdout(&text).contains(&sha), "{}", stdout(&text));

    let dist = dir.parent().unwrap().join("dist");
    let _ = publish(
        &dir,
        &["--dry-run", "--json", "--out", dist.to_str().unwrap()],
    );
    let a = fs::read(staged.join("pub-demo-0.1.0.tar")).unwrap();
    let b = fs::read(dist.join("pub-demo-0.1.0.tar")).unwrap();
    assert!(a == b, "--stage-only and --dry-run archives differ");
    let dry = json_of(&publish(&dir, &["--dry-run", "--json"]));
    let dry_sha = json_obj_get(&dry, "archive")
        .and_then(|a| json_obj_get(a, "sha256"))
        .and_then(json_str)
        .unwrap()
        .to_string();
    assert_eq!(sha, dry_sha);

    for args in [
        vec!["--stage-only"],
        vec!["--stage-only", "--dry-run", "--out", "x"],
    ] {
        let out = publish(&dir, &args);
        assert!(!out.status.success(), "{args:?}");
    }
}

// ---------------------------------------------------------------------------
// Admission: `trout registry verify-release | register-check | admit`
// ---------------------------------------------------------------------------

/// `trout registry yanks` validates a `.trout/yanks.toml` with the library parser and
/// prints its entries as canonical JSON for the index workflows.
#[test]
fn registry_yanks_validates_and_prints_json() {
    let dir = scratch("registry-yanks");
    let file = dir.join("yanks.toml");
    let file_arg = file.to_str().unwrap().to_string();
    let run = |text: &[u8]| {
        fs::write(&file, text).unwrap();
        registry(&dir, &["yanks", "--file", &file_arg])
    };

    let ok = run(
        "# owner requests\n[[yanked]]\nversion = \"0.10.0\"\nreason = \"says \\\"hi\\\" caf\u{e9}\"\n\n\
          [[yanked]]\nversion = \"0.2.0\"\nreason = 'broken'\n"
            .as_bytes(),
    );
    assert!(ok.status.success(), "{}", stderr(&ok));
    assert_eq!(
        stdout(&ok),
        "[{\"reason\":\"broken\",\"version\":\"0.2.0\"},\
         {\"reason\":\"says \\\"hi\\\" caf\u{e9}\",\"version\":\"0.10.0\"}]\n"
    );
    let empty = run(b"");
    assert!(empty.status.success(), "{}", stderr(&empty));
    assert_eq!(stdout(&empty), "[]\n");

    let too_large = vec![b'#'; 64 * 1024 + 1];
    for bad in [
        b"[other]\nx = 1\n".as_slice(),
        b"[[yanked]]\nversion = \"0.1.0\"\n",
        b"[[yanked]]\nversion = \"0.1.0\"\nreason = \"a\"\nextra = \"b\"\n",
        b"[[yanked]]\nversion = \"v0.1.0\"\nreason = \"a\"\n",
        b"[[yanked]]\nversion = \"0.1.0\"\nreason = \"a\\u202e\"\n",
        b"[[yanked]]\nversion = \"0.1.0\"\nreason = \"a\"\n[[yanked]]\nversion = \"0.1.0\"\nreason = \"b\"\n",
        b"[[yanked]]\nversion = \"0.1.0\"\nreason = \"\xff\"\n",
        too_large.as_slice(),
    ] {
        let out = run(bad);
        assert!(!out.status.success(), "accepted {:?}", String::from_utf8_lossy(bad));
        assert!(stdout(&out).is_empty(), "{}", stdout(&out));
        assert!(stderr(&out).starts_with("error"), "{}", stderr(&out));
    }
    let missing = registry(&dir, &["yanks", "--file", "no-such-file.toml"]);
    assert!(!missing.status.success());
    fs::remove_dir_all(&dir).unwrap();
}

mod admission {
    use super::*;
    use std::collections::BTreeMap;
    use trout_check::manifest::{DependencySource, TroutManifest};
    use trout_check::pkg::source::compute_tree_merkle_hash;
    use trout_registry::archive::{ArchiveEntry, ArchiveLimits, extract_tar, write_tar};
    use trout_registry::client::RegistryClient;
    use trout_registry::encoding::{Clock, SystemClock};
    use trout_registry::intake::{DEFAULT_WORKFLOW, GITHUB_ISSUER, Registration};
    use trout_registry::model::{
        Authorization, Blob, Dependency, IdentityKind, RegistryDoc, ReleaseRecord,
    };
    use trout_registry::state::StateDir;
    use trout_registry::testkit::{BundleSpec, Fixture, sign_doc, workflow_identity};
    use trout_registry::transport::DirTransport;

    const REPO: &str = "petal-labs/pub-demo";

    /// Claims are registered a day ago and releases signed an hour ago, so a claim is
    /// pending (not expired) and precedes the signature, whatever the date.
    fn registered_at() -> i64 {
        SystemClock.now() - 86_400
    }

    fn signed_at() -> i64 {
        SystemClock.now() - 3_600
    }

    /// A fixture feed for `trout:public` (the registry `trout publish` records name),
    /// trusting the fixture Sigstore.
    fn public_fixture() -> Fixture {
        public_fixture_expiring(SystemClock.now() + 365 * 86_400)
    }

    /// Admission checks root freshness against the system clock, so the root's expiry is
    /// relative to it.
    fn public_fixture_expiring(expires: i64) -> Fixture {
        let mut f = Fixture::new();
        f.registry_id = "trout:public".into();
        f.root.registry_id = "trout:public".into();
        f.root.expires = expires;
        f.files.clear();
        f.registry_generation = 0;
        f.write_root();
        f.write_registry(BTreeMap::new());
        f
    }

    struct Setup {
        base: PathBuf,
        feed: PathBuf,
        regs: PathBuf,
        fixture: Fixture,
    }

    impl Setup {
        fn new(label: &str) -> Self {
            Self::with_fixture(label, public_fixture())
        }

        fn with_fixture(label: &str, fixture: Fixture) -> Self {
            let base = scratch(label);
            let feed = base.join("feed");
            fixture.write_to(&feed).unwrap();
            let regs = base.join("registrations");
            fs::create_dir_all(&regs).unwrap();
            fs::write(regs.join(".gitkeep"), b"").unwrap();
            Self {
                base,
                feed,
                regs,
                fixture,
            }
        }

        fn register(&self, name: &str, repo: &str) {
            self.register_at(name, repo, registered_at());
        }

        fn register_at(&self, name: &str, repo: &str, at: i64) {
            let reg = Registration {
                name: name.into(),
                repository: repo.into(),
                workflow: DEFAULT_WORKFLOW.into(),
                registered_at: at,
            };
            fs::write(self.regs.join(format!("{name}.json")), reg.to_bytes()).unwrap();
        }

        /// Writes record, bundle (signed by `REPO`'s publish workflow) and archive into
        /// `dir` and returns their paths.
        fn sign(&mut self, dir: &Path, record: &[u8], archive: &[u8], tag: &str) -> [String; 3] {
            self.sign_as(dir, record, archive, &workflow_identity(REPO, tag))
        }

        fn sign_as(
            &mut self,
            dir: &Path,
            record: &[u8],
            archive: &[u8],
            identity: &str,
        ) -> [String; 3] {
            fs::create_dir_all(dir).unwrap();
            let bundle = self
                .fixture
                .bundle(record, &BundleSpec::new(identity, signed_at()));
            let paths = [
                dir.join("release.record.json"),
                dir.join("release.sigstore.json"),
                dir.join("release.tar"),
            ];
            fs::write(&paths[0], record).unwrap();
            fs::write(&paths[1], bundle).unwrap();
            fs::write(&paths[2], archive).unwrap();
            paths.map(|p| p.to_str().unwrap().to_string())
        }

        fn admit(&self, files: &[String; 3], tag: &str, gates: &str, extra: &[&str]) -> Output {
            let mut args = vec![
                "admit",
                "--feed",
                self.feed.to_str().unwrap(),
                "--registrations",
                self.regs.to_str().unwrap(),
                "--record",
                &files[0],
                "--bundle",
                &files[1],
                "--archive",
                &files[2],
                "--tag",
                tag,
                "--gates",
                gates,
            ];
            args.extend_from_slice(extra);
            registry(&self.base, &args)
        }
    }

    fn verdict_ok(out: &Output) -> bool {
        let v = json_of(out);
        json_obj_get(&v, "ok").and_then(json_bool).unwrap()
    }

    fn verdict_errors(out: &Output) -> String {
        let v = json_of(out);
        match json_obj_get(&v, "errors") {
            Some(JsonVal::Array(items)) => items
                .iter()
                .filter_map(json_str)
                .collect::<Vec<_>>()
                .join("\n"),
            other => panic!("errors is not an array: {other:?}"),
        }
    }

    fn verdict_str(out: &Output, key: &str) -> String {
        json_str(json_obj_get(&json_of(out), key).unwrap())
            .unwrap()
            .to_string()
    }

    /// A synthetic record and archive (not a real package) for checks that never reach
    /// the gates.
    fn synthetic(f: &Fixture, name: &str, version: &str) -> (Vec<u8>, Vec<u8>) {
        let archive = format!("{name}-{version} archive bytes").into_bytes();
        (f.record(name, version, &[], &archive).to_bytes(), archive)
    }

    #[test]
    fn verify_release_checks_signature_only() {
        let mut s = Setup::new("verify-release");
        let (record, archive) = synthetic(&s.fixture, "anything", "0.1.0");
        let dir = s.base.join("rel");
        // Signed by an identity nobody authorized: verify-release does not check
        // authorization, only the signature against the root's Sigstore trust.
        let files = s.sign_as(
            &dir,
            &record,
            &archive,
            &workflow_identity("someone/anything", "v0.1.0"),
        );
        let root = s.feed.join("root/1.root.json");
        let root = root.to_str().unwrap();
        let ok = registry(
            &s.base,
            &[
                "verify-release",
                "--record",
                &files[0],
                "--bundle",
                &files[1],
                "--root",
                root,
            ],
        );
        assert!(ok.status.success(), "{}", stderr(&ok));
        let text = stdout(&ok);
        assert!(text.contains("anything 0.1.0"), "{text}");
        assert!(
            text.contains(
                "https://github.com/someone/anything/.github/workflows/publish.yml@refs/tags/v0.1.0"
            ),
            "{text}"
        );

        // Different record bytes under the same bundle fail.
        let other = dir.join("other.record.json");
        let (other_record, _) = synthetic(&s.fixture, "anything", "0.1.1");
        fs::write(&other, other_record).unwrap();
        let bad = registry(
            &s.base,
            &[
                "verify-release",
                "--record",
                other.to_str().unwrap(),
                "--bundle",
                &files[1],
                "--root",
                root,
            ],
        );
        assert!(!bad.status.success());
        assert!(stderr(&bad).contains("E0510"), "{}", stderr(&bad));

        // A root that does not trust the fixture Sigstore fails.
        let mut untrusting = s.fixture.root.clone();
        untrusting.sigstore.rekor_logs.clear();
        let other_root = dir.join("other.root.json");
        fs::write(&other_root, untrusting.to_bytes()).unwrap();
        let bad = registry(
            &s.base,
            &[
                "verify-release",
                "--record",
                &files[0],
                "--bundle",
                &files[1],
                "--root",
                other_root.to_str().unwrap(),
            ],
        );
        assert!(!bad.status.success());

        // A record for another registry than the root's is refused.
        let mut f2 = Fixture::new();
        let (fixture_record, fixture_archive) = synthetic(&f2, "anything", "0.1.0");
        let bundle = f2.bundle(
            &fixture_record,
            &BundleSpec::new(&workflow_identity(REPO, "v0.1.0"), signed_at()),
        );
        let _ = fixture_archive;
        fs::write(dir.join("f.record.json"), &fixture_record).unwrap();
        fs::write(dir.join("f.sigstore.json"), bundle).unwrap();
        let bad = registry(
            &s.base,
            &[
                "verify-release",
                "--record",
                dir.join("f.record.json").to_str().unwrap(),
                "--bundle",
                dir.join("f.sigstore.json").to_str().unwrap(),
                "--root",
                root,
            ],
        );
        assert!(!bad.status.success());
        assert!(stderr(&bad).contains("E0504"), "{}", stderr(&bad));
        fs::remove_dir_all(&s.base).unwrap();
    }

    #[test]
    fn register_check_cli() {
        let s = Setup::new("register-check");
        s.register("trout-json", "someone/trout-json");
        let check = |name: &str, repo: &str, extra: &[&str]| {
            let mut args = vec![
                "register-check",
                "--feed",
                s.feed.to_str().unwrap(),
                "--registrations",
                s.regs.to_str().unwrap(),
                "--name",
                name,
                "--repository",
                repo,
            ];
            args.extend_from_slice(extra);
            registry(&s.base, &args)
        };
        let ok = check("trout-fresh", "Petal-Labs/trout-fresh", &[]);
        assert!(ok.status.success(), "{}", stderr(&ok));
        // Prints the claim to commit as `registrations/<name>.json`.
        let reg = Registration::parse(&ok.stdout).unwrap();
        assert_eq!(reg.name, "trout-fresh");
        assert_eq!(reg.repository, "Petal-Labs/trout-fresh");
        assert_eq!(reg.workflow, DEFAULT_WORKFLOW);

        let ok = check(
            "trout-other",
            "petal-labs/trout-other",
            &["--workflow", ".github/workflows/release.yml"],
        );
        assert!(ok.status.success(), "{}", stderr(&ok));
        assert_eq!(
            Registration::parse(&ok.stdout).unwrap().workflow,
            ".github/workflows/release.yml"
        );

        for (name, repo, code) in [
            ("trout-json", "petal-labs/trout-json", "E0503"),
            ("tr0ut-json", "petal-labs/trout-json", "E0503"),
            ("trout", "petal-labs/trout", "E0503"),
            ("trout-internal", "petal-labs/x", "E0503"),
            ("Bad_Name", "petal-labs/x", "E0503"),
            ("trout-fresh", "petal-labs", "E0501"),
        ] {
            let out = check(name, repo, &[]);
            assert!(!out.status.success(), "{name} accepted");
            assert!(stderr(&out).contains(code), "{name}: {}", stderr(&out));
            assert!(stdout(&out).is_empty(), "{name}: {}", stdout(&out));
        }
        fs::remove_dir_all(&s.base).unwrap();
    }

    #[test]
    fn admit_rejects_before_any_gate() {
        let mut s = Setup::new("admit-early");
        s.register("pub-demo", REPO);
        let (record, archive) = synthetic(&s.fixture, "pub-demo", "0.1.0");
        let dir = s.base.join("rel");
        let files = s.sign(&dir, &record, &archive, "v0.1.0");
        // Both gate modes check the tag, the signature and the authorization first.
        for gates in ["static", "test"] {
            let out = s.admit(&files, "v0.2.0", gates, &[]);
            assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
            assert!(!verdict_ok(&out));
            assert_eq!(verdict_str(&out, "status"), "rejected");
            assert!(
                verdict_errors(&out).contains("E0504"),
                "{}",
                verdict_errors(&out)
            );
            assert_eq!(
                json_obj_get(&json_of(&out), "gate_results"),
                Some(&JsonVal::Null)
            );
        }
        // Unauthorized signer: rejected in both modes before extraction.
        let files = s.sign_as(
            &dir,
            &record,
            &archive,
            &workflow_identity("mallory/pub-demo", "v0.1.0"),
        );
        for gates in ["static", "test"] {
            let out = s.admit(&files, "v0.1.0", gates, &[]);
            assert_eq!(out.status.code(), Some(1));
            assert!(
                verdict_errors(&out).contains("E0512"),
                "{}",
                verdict_errors(&out)
            );
        }
        // An expired pending claim authorizes nothing.
        s.register_at("pub-demo", REPO, SystemClock.now() - 31 * 86_400);
        let files = s.sign(&dir, &record, &archive, "v0.1.0");
        let out = s.admit(&files, "v0.1.0", "static", &[]);
        assert_eq!(out.status.code(), Some(1));
        assert!(
            verdict_errors(&out).contains("E0512"),
            "{}",
            verdict_errors(&out)
        );
        // Unknown gate mode is a usage error.
        let out = s.admit(&files, "v0.1.0", "all", &[]);
        assert!(!out.status.success());
        assert!(stderr(&out).contains("--gates"), "{}", stderr(&out));
        fs::remove_dir_all(&s.base).unwrap();
    }

    #[test]
    fn expired_root_refuses_registration_and_admission() {
        let mut s = Setup::with_fixture(
            "expired-root",
            public_fixture_expiring(SystemClock.now() - 60),
        );
        let out = registry(
            &s.base,
            &[
                "register-check",
                "--feed",
                s.feed.to_str().unwrap(),
                "--registrations",
                s.regs.to_str().unwrap(),
                "--name",
                "trout-fresh",
                "--repository",
                "petal-labs/trout-fresh",
            ],
        );
        assert!(!out.status.success());
        assert!(stderr(&out).contains("E0507"), "{}", stderr(&out));

        s.register("pub-demo", REPO);
        let (record, archive) = synthetic(&s.fixture, "pub-demo", "0.1.0");
        let files = s.sign(&s.base.join("rel"), &record, &archive, "v0.1.0");
        // A stale root is not the release's fault: admission could not decide (exit 3).
        for gates in ["static", "test"] {
            let out = s.admit(&files, "v0.1.0", gates, &[]);
            assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
            assert_eq!(verdict_str(&out, "status"), "error");
            assert!(!verdict_ok(&out));
            assert!(
                verdict_errors(&out).contains("E0507"),
                "{}",
                verdict_errors(&out)
            );
            assert!(
                stderr(&out).contains("could not decide"),
                "{}",
                stderr(&out)
            );
        }
        fs::remove_dir_all(&s.base).unwrap();
    }

    /// Exit 3 (`status: error`) means admission could not decide: unreadable inputs or
    /// feed, and a build that cannot produce the pinned toolchain values. Exit 1 stays a
    /// rejection of the release.
    #[test]
    fn admit_exits_3_when_it_cannot_decide() {
        let mut s = Setup::new("admit-undecided");
        s.register("pub-demo", REPO);
        let (record, archive) = synthetic(&s.fixture, "pub-demo", "0.1.0");
        let files = s.sign(&s.base.join("rel"), &record, &archive, "v0.1.0");

        // An unreadable archive is an IO error.
        let missing = [
            files[0].clone(),
            files[1].clone(),
            s.base.join("rel/missing.tar").to_str().unwrap().to_string(),
        ];
        let out = s.admit(&missing, "v0.1.0", "static", &[]);
        assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
        assert_eq!(verdict_str(&out, "status"), "error");
        assert_eq!(
            verdict_str(&out, "record_sha256"),
            trout_kernel::sha256_hex(&record)
        );

        // A feed without a root cannot be read: not the release's fault either.
        fs::remove_file(s.feed.join("root/1.root.json")).unwrap();
        let out = s.admit(&files, "v0.1.0", "static", &[]);
        assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
        assert_eq!(verdict_str(&out, "status"), "error");
        fs::remove_dir_all(&s.base).unwrap();

        // A tag that does not match the record is still a rejection.
        let mut s = Setup::new("admit-still-rejects");
        s.register("pub-demo", REPO);
        let files = s.sign(&s.base.join("rel"), &record, &archive, "v0.1.0");
        let out = s.admit(&files, "v0.1.1", "static", &[]);
        assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
        assert_eq!(verdict_str(&out, "status"), "rejected");
        fs::remove_dir_all(&s.base).unwrap();
    }

    /// A cvc5 whose version cannot be read means this build cannot produce the pinned
    /// verifier profile: the static gate could not decide.
    #[test]
    fn admit_exits_3_when_the_toolchain_pin_is_unsatisfiable() {
        if skip_without_cvc5("admit_exits_3_when_the_toolchain_pin_is_unsatisfiable") {
            return;
        }
        let mut s = Setup::new("admit-no-pin");
        s.register("pub-demo", REPO);
        let (record, archive) = dry_run_release(&s);
        let files = s.sign(&s.base.join("rel"), &record, &archive, "v0.1.0");
        let stub = s.base.join("cvc5-garbled");
        fs::write(&stub, "#!/bin/sh\necho 'not a cvc5 banner'\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let out = Command::new(trout_bin())
            .args([
                "registry",
                "admit",
                "--feed",
                s.feed.to_str().unwrap(),
                "--registrations",
                s.regs.to_str().unwrap(),
                "--record",
                &files[0],
                "--bundle",
                &files[1],
                "--archive",
                &files[2],
                "--tag",
                "v0.1.0",
                "--gates",
                "static",
            ])
            .env("TROUT_CVC5", &stub)
            .current_dir(&s.base)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
        assert_eq!(verdict_str(&out, "status"), "error");
        assert!(
            verdict_errors(&out).contains("cvc5"),
            "{}",
            verdict_errors(&out)
        );
        fs::remove_dir_all(&s.base).unwrap();
    }

    /// Runs `trout publish --dry-run --out dist` on the fixture package; returns the record
    /// and archive bytes.
    fn dry_run_release(s: &Setup) -> (Vec<u8>, Vec<u8>) {
        let pkg = s.base.join("pkg");
        copy_tree(&fixture_dir(), &pkg);
        let dist = s.base.join("dist");
        let out = publish(&pkg, &["--dry-run", "--out", dist.to_str().unwrap()]);
        assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
        (
            fs::read(dist.join("pub-demo-0.1.0.record.json")).unwrap(),
            fs::read(dist.join("pub-demo-0.1.0.tar")).unwrap(),
        )
    }

    #[test]
    fn admit_accepts_dry_run_release() {
        if skip_without_cvc5("admit_accepts_dry_run_release") {
            return;
        }
        let mut s = Setup::new("admit-ok");
        s.register("pub-demo", REPO);
        let (record, archive) = dry_run_release(&s);
        let files = s.sign(&s.base.join("rel"), &record, &archive, "v0.1.0");
        let out_dir = s.base.join("verdict");
        let out = s.admit(
            &files,
            "v0.1.0",
            "static",
            &["--out", out_dir.to_str().unwrap()],
        );
        assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
        assert!(verdict_ok(&out));
        assert_eq!(verdict_str(&out, "status"), "admitted");
        assert_eq!(verdict_str(&out, "gates"), "static");
        assert_eq!(verdict_str(&out, "name"), "pub-demo");
        assert_eq!(verdict_str(&out, "version"), "0.1.0");
        assert_eq!(
            verdict_str(&out, "record_sha256"),
            trout_kernel::sha256_hex(&record)
        );
        let signer = json_obj_get(&json_of(&out), "signer").unwrap().clone();
        assert_eq!(
            json_str(json_obj_get(&signer, "identity").unwrap()).unwrap(),
            workflow_identity(REPO, "v0.1.0")
        );
        assert_eq!(fs::read(out_dir.join("verdict.json")).unwrap(), out.stdout);
        assert!(out_dir.join("gates.log").is_file());

        let out = s.admit(&files, "v0.1.0", "test", &[]);
        assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
        assert_eq!(verdict_str(&out, "gates"), "test");
        fs::remove_dir_all(&s.base).unwrap();
    }

    /// Ruling AB: admission re-derives every record field from the archive and rejects
    /// any difference. Each field is changed in turn, re-signed by the authorized
    /// workflow, and must be rejected.
    #[test]
    fn rejects_record_summary_mismatch() {
        if skip_without_cvc5("rejects_record_summary_mismatch") {
            return;
        }
        let mut s = Setup::new("admit-mismatch");
        s.register("pub-demo", REPO);
        let (record_bytes, archive) = dry_run_release(&s);
        let original = ReleaseRecord::parse(&record_bytes).unwrap();
        let zero = format!("sha256:{}", "0".repeat(64));
        // (field, how to change it, whether the comparison itself must name it)
        type Change = fn(&mut ReleaseRecord, &str);
        let changes: Vec<(&str, Change, bool)> = vec![
            (
                "registry_id",
                |r, _| r.registry_id = "trout:other".into(),
                false,
            ),
            ("name", |r, _| r.name = "pub-demo-two".into(), false),
            ("version", |r, _| r.version = "0.1.1".into(), false),
            (
                "dependencies",
                |r, _| {
                    r.dependencies.push(Dependency {
                        registry_id: "trout:public".into(),
                        name: "trout-json".into(),
                        req: "^1.0.0".into(),
                    })
                },
                true,
            ),
            ("archive", |r, _| r.archive.size += 1, false),
            ("archive", |r, _| r.archive.sha256 = "0".repeat(64), false),
            (
                "source_tree_hash",
                |r, z| r.source_tree_hash = z.into(),
                true,
            ),
            (
                "spec_closure_hash",
                |r, z| r.spec_closure_hash = z.into(),
                true,
            ),
            (
                "proof_manifest",
                |r, _| {
                    r.proof_manifest = Some(Blob {
                        sha256: "0".repeat(64),
                        size: 1,
                    })
                },
                true,
            ),
            (
                "toolchain",
                |r, _| r.toolchain = "trout 0.0.0+0000000".into(),
                true,
            ),
            (
                "verifier_profile",
                |r, _| r.verifier_profile = "cvc5 0.0.0;other".into(),
                true,
            ),
            ("effects", |r, _| r.effects = vec!["IO".into()], true),
            (
                "ffi",
                |r, _| {
                    r.effects = vec!["FFI".into()];
                    r.ffi = vec!["libz".into()];
                },
                true,
            ),
            (
                "unverified",
                |r, _| r.unverified = vec!["pub_demo::add".into()],
                true,
            ),
            ("proof_counts", |r, _| r.proof_counts.obligations += 1, true),
        ];
        for (i, (field, change, named)) in changes.into_iter().enumerate() {
            let mut record = original.clone();
            change(&mut record, &zero);
            assert_ne!(record, original, "{field}: change had no effect");
            let bytes = record.to_bytes();
            let tag = format!("v{}", record.version);
            let files = s.sign(&s.base.join(format!("rel-{i}")), &bytes, &archive, &tag);
            let out = s.admit(&files, &tag, "static", &[]);
            assert_eq!(
                out.status.code(),
                Some(1),
                "{field}: changed record admitted\n{}",
                stdout(&out)
            );
            assert!(!verdict_ok(&out), "{field}");
            let errors = verdict_errors(&out);
            if named {
                assert!(
                    errors.contains(&format!("`{field}`")),
                    "{field} not named: {errors}"
                );
            }
        }
        fs::remove_dir_all(&s.base).unwrap();
    }

    /// Runs `trout registry` with `TROUT_INDEX_KEY` set to `key` (or unset).
    fn registry_with_key(dir: &Path, key: Option<&str>, args: &[&str]) -> Output {
        let mut cmd = Command::new(trout_bin());
        cmd.arg("registry").args(args).current_dir(dir);
        match key {
            Some(k) => cmd.env("TROUT_INDEX_KEY", k),
            None => cmd.env_remove("TROUT_INDEX_KEY"),
        };
        cmd.output().expect("run trout registry")
    }

    fn seed_var(seed: u8) -> String {
        format!(
            "trout-ed25519-seed:{}",
            trout_registry::encoding::b64_encode(&[seed; 32])
        )
    }

    #[test]
    fn apply_refresh_and_generation_cli() {
        let mut s = Setup::new("apply-cli");
        s.register("pub-demo", REPO);
        let (record, archive) = synthetic(&s.fixture, "pub-demo", "0.1.0");
        let work = s.base.join("work");
        s.sign(&work.join("rel"), &record, &archive, "v0.1.0");
        let changes = work.join("changes.json");
        fs::write(
            &changes,
            "[{\"archive\":\"rel/release.tar\",\"bundle\":\"rel/release.sigstore.json\",\
             \"kind\":\"release\",\"record\":\"rel/release.record.json\",\
             \"registration\":\"pub-demo\",\"tag\":\"v0.1.0\"}]\n",
        )
        .unwrap();
        let feed = s.feed.to_str().unwrap().to_string();
        let regs = s.regs.to_str().unwrap().to_string();
        let apply = |key: Option<&str>, generation: &str| {
            registry_with_key(
                &s.base,
                key,
                &[
                    "apply",
                    "--feed",
                    &feed,
                    "--registrations",
                    &regs,
                    "--changes",
                    changes.to_str().unwrap(),
                    "--expected-generation",
                    generation,
                ],
            )
        };
        let generation = || {
            let out = registry(&s.base, &["generation", "--feed", &feed]);
            assert!(out.status.success(), "{}", stderr(&out));
            let text = stdout(&out);
            let (generation, digest) = text.split_once('\n').unwrap();
            assert_eq!(
                digest,
                format!(
                    "feed-digest {}\n",
                    trout_registry::feed::feed_digest(&s.feed).unwrap()
                )
            );
            format!("{generation}\n")
        };
        assert_eq!(generation(), "1\n");
        let index_path = s.feed.join("index/pu/b-/pub-demo.json");

        // The key comes only from the environment and must be the root's index key.
        let out = apply(None, "1");
        assert!(!out.status.success());
        assert!(stderr(&out).contains("TROUT_INDEX_KEY"), "{}", stderr(&out));
        let wrong = seed_var(99);
        let out = apply(Some(&wrong), "1");
        assert!(!out.status.success());
        assert!(stderr(&out).contains("E0521"), "{}", stderr(&out));
        assert!(!stderr(&out).contains(&wrong[20..]));
        assert!(!index_path.exists());
        let out = apply(Some(&seed_var(10)), "x");
        assert!(!out.status.success());
        assert!(stderr(&out).contains("--expected-generation"));

        let key = seed_var(10);
        let out = apply(Some(&key), "1");
        assert!(out.status.success(), "{}", stderr(&out));
        let text = stdout(&out);
        assert!(text.contains("listed pub-demo 0.1.0\n"), "{text}");
        assert!(text.contains("generation 2\n"), "{text}");
        assert!(
            text.contains("removed registration pub-demo.json"),
            "{text}"
        );
        assert!(!text.contains(&key[20..]) && !stderr(&out).contains(&key[20..]));
        assert!(index_path.exists());
        assert!(!s.regs.join("pub-demo.json").exists());
        assert!(s.regs.join(".gitkeep").exists());
        assert_eq!(generation(), "2\n");

        // A retry from the old generation is refused; from the new one it is a no-op,
        // even though the claim file is gone.
        let out = apply(Some(&key), "1");
        assert!(!out.status.success());
        assert!(stderr(&out).contains("E0508"), "{}", stderr(&out));
        let out = apply(Some(&key), "2");
        assert!(out.status.success(), "{}", stderr(&out));
        assert!(stdout(&out).contains("unchanged pub-demo 0.1.0"));
        fs::write(
            s.regs.join("pub-demo.json"),
            Registration {
                name: "pub-demo".into(),
                repository: REPO.into(),
                workflow: DEFAULT_WORKFLOW.into(),
                registered_at: registered_at(),
            }
            .to_bytes(),
        )
        .unwrap();
        let out = apply(Some(&key), "2");
        assert!(out.status.success(), "{}", stderr(&out));
        assert!(stdout(&out).contains("unchanged pub-demo 0.1.0"));
        assert!(stdout(&out).contains("generation 2\n"));
        // Only names first listed by an apply lose their claim file.
        assert!(s.regs.join("pub-demo.json").exists());

        let refresh = |generation: &str| {
            registry_with_key(
                &s.base,
                Some(&key),
                &[
                    "refresh",
                    "--feed",
                    &feed,
                    "--expected-generation",
                    generation,
                ],
            )
        };
        let out = refresh("1");
        assert!(!out.status.success());
        assert!(stderr(&out).contains("E0508"), "{}", stderr(&out));
        let out = refresh("2");
        assert!(out.status.success(), "{}", stderr(&out));
        assert_eq!(stdout(&out), "nothing to refresh; generation 2\n");
        fs::remove_dir_all(&s.base).unwrap();
    }

    // -----------------------------------------------------------------------
    // Local end to end: register, dry run, sign, admit, apply, resolve
    // -----------------------------------------------------------------------

    /// The fixture's index key, as `TROUT_INDEX_KEY` carries it.
    fn index_key_var() -> String {
        seed_var(10)
    }

    /// Writes a `--changes` file in `dir` listing one release whose record, bundle and
    /// archive are the given file names in `dir`.
    fn release_changes(
        dir: &Path,
        record: &str,
        bundle: &str,
        archive: &str,
        name: &str,
        tag: &str,
    ) -> PathBuf {
        let path = dir.join("changes.json");
        fs::write(
            &path,
            format!(
                "[{{\"archive\":\"{archive}\",\"bundle\":\"{bundle}\",\"kind\":\"release\",\
                 \"record\":\"{record}\",\"registration\":\"{name}\",\"tag\":\"{tag}\"}}]\n"
            ),
        )
        .unwrap();
        path
    }

    fn apply_changes(s: &Setup, changes: &Path, generation: &str) -> Output {
        registry_with_key(
            &s.base,
            Some(&index_key_var()),
            &[
                "apply",
                "--feed",
                s.feed.to_str().unwrap(),
                "--registrations",
                s.regs.to_str().unwrap(),
                "--changes",
                changes.to_str().unwrap(),
                "--expected-generation",
                generation,
            ],
        )
    }

    /// The first line `trout registry generation` prints (the generation).
    fn feed_generation(s: &Setup) -> String {
        format!("{}\n", generation_output(s).0)
    }

    /// `trout registry generation`: the generation and the `feed-digest` value.
    fn generation_output(s: &Setup) -> (String, String) {
        let out = registry(&s.base, &["generation", "--feed", s.feed.to_str().unwrap()]);
        assert!(out.status.success(), "{}", stderr(&out));
        let text = stdout(&out);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        let digest = lines[1]
            .strip_prefix("feed-digest ")
            .expect("feed-digest line");
        (lines[0].to_string(), digest.to_string())
    }

    /// A client for the feed with a fresh state directory, anchored at root 1.
    fn feed_client(s: &Setup) -> RegistryClient<SystemClock> {
        let (root, sig) = s.fixture.root_bytes(1);
        RegistryClient::new(
            "trout:public",
            &root,
            &sig,
            vec![Box::new(DirTransport::new(&s.feed))],
            StateDir::new(scratch("e2e-client-state")),
            SystemClock,
        )
        .unwrap()
    }

    #[test]
    fn local_publish_end_to_end() {
        if skip_without_cvc5("local_publish_end_to_end") {
            return;
        }
        let mut s = Setup::new("e2e");
        let feed = s.feed.to_str().unwrap().to_string();
        let regs = s.regs.to_str().unwrap().to_string();
        assert_eq!(feed_generation(&s), "1\n");

        // 1. The name is free: register-check prints the claim, which is committed.
        let out = registry(
            &s.base,
            &[
                "register-check",
                "--feed",
                &feed,
                "--registrations",
                &regs,
                "--name",
                "pub-demo",
                "--repository",
                REPO,
            ],
        );
        assert!(out.status.success(), "{}", stderr(&out));
        fs::write(s.regs.join("pub-demo.json"), &out.stdout).unwrap();

        // 2. The publisher's dry run writes the record and the archive.
        let pkg = s.base.join("pkg");
        copy_tree(&fixture_dir(), &pkg);
        let dist = s.base.join("dist");
        let out = publish(
            &pkg,
            &["--dry-run", "--json", "--out", dist.to_str().unwrap()],
        );
        assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
        let dry_sha = json_obj_get(&json_of(&out), "archive")
            .and_then(|a| json_obj_get(a, "sha256"))
            .and_then(json_str)
            .unwrap()
            .to_string();
        let record = fs::read(dist.join("pub-demo-0.1.0.record.json")).unwrap();

        // 3. The sign job (the fixture Sigstore here) signs the record.
        let bundle = s
            .fixture
            .sign_record_file(&record, &workflow_identity(REPO, "v0.1.0"));
        fs::write(dist.join("pub-demo-0.1.0.sigstore.json"), bundle).unwrap();
        let files = [
            "pub-demo-0.1.0.record.json",
            "pub-demo-0.1.0.sigstore.json",
            "pub-demo-0.1.0.tar",
        ]
        .map(|f| dist.join(f).to_str().unwrap().to_string());

        // 4. Intake admits it with both gate sets.
        for gates in ["static", "test"] {
            let out = s.admit(&files, "v0.1.0", gates, &[]);
            assert!(
                out.status.success(),
                "{gates}: {}\n{}",
                stdout(&out),
                stderr(&out)
            );
            assert!(verdict_ok(&out), "{gates}");
            assert_eq!(verdict_str(&out, "status"), "admitted");
            assert_eq!(
                verdict_str(&out, "record_sha256"),
                trout_kernel::sha256_hex(&record)
            );
        }

        // 5. apply lists it from the generation it read.
        let changes = release_changes(
            &dist,
            "pub-demo-0.1.0.record.json",
            "pub-demo-0.1.0.sigstore.json",
            "pub-demo-0.1.0.tar",
            "pub-demo",
            "v0.1.0",
        );
        let out = apply_changes(&s, &changes, "1");
        assert!(out.status.success(), "{}", stderr(&out));
        assert!(stdout(&out).contains("listed pub-demo 0.1.0\n"));
        assert_eq!(feed_generation(&s), "2\n");
        assert!(!s.regs.join("pub-demo.json").exists());

        // 6. A client resolves the version and downloads the dry run's archive.
        let mut client = feed_client(&s);
        let list = client.resolve("pub-demo").unwrap();
        let versions: Vec<&str> = list
            .selectable()
            .iter()
            .map(|e| e.version.as_str())
            .collect();
        assert_eq!(versions, vec!["0.1.0"]);
        let release = client.release("pub-demo", "0.1.0").unwrap();
        assert_eq!(release.record_sha256, trout_kernel::sha256_hex(&record));
        assert_eq!(release.evidence.identity, workflow_identity(REPO, "v0.1.0"));
        let blob = client.fetch_blob(&release.record.archive).unwrap();
        assert_eq!(trout_kernel::sha256_hex(&blob), dry_sha);
        assert_eq!(blob, fs::read(dist.join("pub-demo-0.1.0.tar")).unwrap());
        fs::remove_dir_all(&s.base).unwrap();
    }

    #[test]
    fn concurrent_publishers_one_wins() {
        let mut s = Setup::new("concurrent");
        let mut changes = Vec::new();
        for name in ["pub-alpha", "pub-beta"] {
            let repo = format!("petal-labs/{name}");
            s.register(name, &repo);
            let (record, archive) = synthetic(&s.fixture, name, "0.1.0");
            let dir = s.base.join(name);
            s.sign_as(&dir, &record, &archive, &workflow_identity(&repo, "v0.1.0"));
            changes.push(release_changes(
                &dir,
                "release.record.json",
                "release.sigstore.json",
                "release.tar",
                name,
                "v0.1.0",
            ));
        }
        // Both publishers read generation 1.
        assert_eq!(feed_generation(&s), "1\n");
        let out = apply_changes(&s, &changes[0], "1");
        assert!(out.status.success(), "{}", stderr(&out));
        assert!(stdout(&out).contains("listed pub-alpha 0.1.0\n"));
        assert_eq!(feed_generation(&s), "2\n");

        // The second apply from the same generation loses and changes nothing.
        let beta_index = s.feed.join("index/pu/b-/pub-beta.json");
        let out = apply_changes(&s, &changes[1], "1");
        assert!(!out.status.success());
        assert!(stderr(&out).contains("E0508"), "{}", stderr(&out));
        assert!(!beta_index.exists());
        assert!(s.regs.join("pub-beta.json").exists());
        assert_eq!(feed_generation(&s), "2\n");

        // Re-run from the generation it reads now: it succeeds and both are listed.
        let out = apply_changes(&s, &changes[1], "2");
        assert!(out.status.success(), "{}", stderr(&out));
        assert!(stdout(&out).contains("listed pub-beta 0.1.0\n"));
        assert_eq!(feed_generation(&s), "3\n");
        let mut client = feed_client(&s);
        for name in ["pub-alpha", "pub-beta"] {
            let list = client.resolve(name).unwrap();
            assert_eq!(list.entries.len(), 1, "{name}");
            let release = client.release(name, "0.1.0").unwrap();
            client.fetch_blob(&release.record.archive).unwrap();
        }
        fs::remove_dir_all(&s.base).unwrap();
    }

    /// Ruling AH: after an index key rotation, `refresh` re-signs only with the digest
    /// `generation` printed for the trusted working copy, and prints what it re-signed.
    #[test]
    fn rotation_refresh_cli_needs_the_feed_digest() {
        let mut s = Setup::new("rotate-cli");
        s.register("pub-demo", REPO);
        let (record, archive) = synthetic(&s.fixture, "pub-demo", "0.1.0");
        let dir = s.base.join("rel");
        s.sign(&dir, &record, &archive, "v0.1.0");
        let changes = release_changes(
            &dir,
            "release.record.json",
            "release.sigstore.json",
            "release.tar",
            "pub-demo",
            "v0.1.0",
        );
        let out = apply_changes(&s, &changes, "1");
        assert!(out.status.success(), "{}", stderr(&out));
        let (generation, digest) = generation_output(&s);
        assert_eq!(generation, "2");

        // Root 2 names a new index key (seed 11).
        let new_key = trout_registry::testkit::ed_key(11);
        s.fixture.rotate_root(None, |r| {
            r.index_keys.keys = vec![trout_registry::testkit::ed_pub(&new_key)]
        });
        for rel in ["root/2.root.json", "root/2.root.json.sig"] {
            fs::write(s.feed.join(rel), &s.fixture.files[rel]).unwrap();
        }
        assert_eq!(generation_output(&s), (generation, digest.clone()));
        let feed = s.feed.to_str().unwrap().to_string();
        let refresh = |extra: &[&str]| {
            let mut args = vec!["refresh", "--feed", &feed, "--expected-generation", "2"];
            args.extend_from_slice(extra);
            registry_with_key(&s.base, Some(&seed_var(11)), &args)
        };
        let out = refresh(&[]);
        assert!(!out.status.success());
        assert!(
            stderr(&out).contains("--expected-feed-digest"),
            "{}",
            stderr(&out)
        );
        let wrong = format!("sha256:{}", "0".repeat(64));
        let out = refresh(&["--expected-feed-digest", &wrong]);
        assert!(!out.status.success());
        assert!(stderr(&out).contains("E0509"), "{}", stderr(&out));

        let out = refresh(&["--expected-feed-digest", &digest]);
        assert!(out.status.success(), "{}", stderr(&out));
        assert_eq!(stdout(&out), "refreshed; generation 3\n");
        let summary = stderr(&out);
        assert!(summary.contains("package pub-demo\n"), "{summary}");
        assert!(
            summary.contains("  version 0.1.0 record sha256:"),
            "{summary}"
        );
        assert!(
            summary.contains(&format!(
                "  owner uri {} ",
                trout_registry::intake::Registration {
                    name: "pub-demo".into(),
                    repository: REPO.into(),
                    workflow: DEFAULT_WORKFLOW.into(),
                    registered_at: 0,
                }
                .owner()
                .identity
            )),
            "{summary}"
        );
        assert!(summary.contains("blob_routes: none\n"), "{summary}");
        let mut client = feed_client(&s);
        let release = client.release("pub-demo", "0.1.0").unwrap();
        client.fetch_blob(&release.record.archive).unwrap();
        fs::remove_dir_all(&s.base).unwrap();
    }

    /// Ruling AI: whoever held the old key wrote the documents the rotation summary shows;
    /// their text reaches the operator's terminal only escaped.
    #[test]
    fn rotation_summary_escapes_document_text() {
        let mut s = Setup::new("rotate-escape");
        let hostile =
            "https://github.com/o/r/.github/workflows/publish.yml@refs/tags/\u{1b}[2Jv\u{202e}*";
        s.fixture.set_owners(
            "pub-hostile",
            vec![trout_registry::model::Authorization {
                kind: trout_registry::model::IdentityKind::Uri,
                identity: hostile.into(),
                issuer: "https://token.actions.githubusercontent.com\r\u{2028}".into(),
                not_before: 0,
                not_after: None,
            }],
        );
        s.fixture.write_to(&s.feed).unwrap();
        let (generation, digest) = generation_output(&s);
        let new_key = trout_registry::testkit::ed_key(11);
        s.fixture.rotate_root(None, |r| {
            r.index_keys.keys = vec![trout_registry::testkit::ed_pub(&new_key)]
        });
        for rel in ["root/2.root.json", "root/2.root.json.sig"] {
            fs::write(s.feed.join(rel), &s.fixture.files[rel]).unwrap();
        }
        let out = registry_with_key(
            &s.base,
            Some(&seed_var(11)),
            &[
                "refresh",
                "--feed",
                s.feed.to_str().unwrap(),
                "--expected-generation",
                &generation,
                "--expected-feed-digest",
                &digest,
            ],
        );
        assert!(out.status.success(), "{}", stderr(&out));
        let summary = stderr(&out);
        assert!(
            summary.contains(
                "  owner uri https://github.com/o/r/.github/workflows/publish.yml@refs/tags/\
                 \\u{1b}[2Jv\\u{202e}* (issuer https://token.actions.githubusercontent.com\
                 \\u{d}\\u{2028}, "
            ),
            "{summary}"
        );
        // No raw hazard reaches the terminal; the only line breaks are the summary's own.
        assert!(!out.stderr.contains(&0x1b) && !out.stderr.contains(&b'\r'));
        for c in ['\u{202e}', '\u{2028}'] {
            assert!(!summary.contains(c), "raw U+{:04X}", c as u32);
        }
        assert!(summary.lines().all(|l| !l.is_empty()));
        fs::remove_dir_all(&s.base).unwrap();
    }

    /// Ruling AJ: record text quoted in a rejection can never start a log line, so it
    /// cannot issue GitHub Actions workflow commands in the intake logs.
    #[test]
    fn admit_rejection_cannot_inject_log_lines() {
        let mut s = Setup::new("admit-inject");
        s.register("pub-demo", REPO);
        let archive = b"pub-demo-0.1.0 archive bytes".to_vec();
        let mut record = s.fixture.record("pub-demo", "0.1.0", &[], &archive);
        record.effects = vec!["Net\n::error::injected\r\n::warning file=x::y".into()];
        let files = s.sign(&s.base.join("rel"), &record.to_bytes(), &archive, "v0.1.0");
        for gates in ["static", "test"] {
            let out = s.admit(&files, "v0.1.0", gates, &[]);
            assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
            let err = stderr(&out);
            assert!(err.contains("admission rejected"), "{err}");
            assert!(err.contains("\\u{a}::error::injected"), "{err}");
            for text in [&err, &stdout(&out)] {
                assert!(
                    text.lines().all(|l| !l.trim_start().starts_with("::")),
                    "{text}"
                );
            }
            assert!(!out.stderr.contains(&b'\r'));
            assert!(verdict_errors(&out).contains("\\u{a}::error::injected"));
        }
        fs::remove_dir_all(&s.base).unwrap();
    }

    /// Ruling AK: verdict values stay exact for machine consumers, while the JSON text
    /// carries no raw terminal hazards.
    #[test]
    fn verdict_values_are_exact_and_terminal_safe() {
        let identity = "https://github.com/petal-labs/pub-demo/.github/workflows/publish.yml@refs/tags/v0.1.0\u{7f}\u{1b}[2J";
        let issuer = "https://issuer.example/\u{202e}\u{2028}\u{85}\u{9b}\u{7f}x";
        let mut f = public_fixture();
        f.root.sigstore.oidc_issuers.push(issuer.into());
        f.files.clear();
        f.registry_generation = 0;
        f.write_root();
        f.write_registry(BTreeMap::new());
        f.set_owners(
            "pub-demo",
            vec![trout_registry::model::Authorization {
                kind: trout_registry::model::IdentityKind::Uri,
                identity: identity.into(),
                issuer: issuer.into(),
                not_before: 0,
                not_after: None,
            }],
        );
        let mut s = Setup::with_fixture("verdict-exact", f);
        let (record, archive) = synthetic(&s.fixture, "pub-demo", "0.1.0");
        let dir = s.base.join("rel");
        fs::create_dir_all(&dir).unwrap();
        let mut spec = BundleSpec::new(identity, signed_at());
        spec.issuer = issuer.into();
        let bundle = s.fixture.bundle(&record, &spec);
        let files = [
            ("release.record.json", record.as_slice()),
            ("release.sigstore.json", bundle.as_slice()),
            ("release.tar", archive.as_slice()),
        ]
        .map(|(name, bytes)| {
            fs::write(dir.join(name), bytes).unwrap();
            dir.join(name).to_str().unwrap().to_string()
        });
        // Authorized, so the signer is reported; the synthetic archive then fails.
        let out = s.admit(&files, "v0.1.0", "static", &[]);
        assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
        let signer = json_obj_get(&json_of(&out), "signer").unwrap().clone();
        assert_eq!(
            json_str(json_obj_get(&signer, "identity").unwrap()).unwrap(),
            identity
        );
        assert_eq!(
            json_str(json_obj_get(&signer, "issuer").unwrap()).unwrap(),
            issuer
        );
        let raw = String::from_utf8(out.stdout.clone()).unwrap();
        for c in [
            '\u{7f}', '\u{1b}', '\u{85}', '\u{9b}', '\u{202e}', '\u{2028}', '\r',
        ] {
            assert!(!raw.contains(c), "raw U+{:04X} in stdout", c as u32);
        }
        assert!(raw.contains("\\u202e") && raw.contains("\\u007f"), "{raw}");
        fs::remove_dir_all(&s.base).unwrap();
    }

    /// `trout registry expired-claims` lists the unlisted claims at least 30 days old.
    #[test]
    fn expired_claims_cli() {
        let s = Setup::new("expired-claims");
        let now = SystemClock.now();
        s.register_at("stale-one", REPO, now - 31 * 86_400);
        s.register_at("fresh-one", "petal-labs/fresh-one", now - 86_400);
        s.register_at("listed-old", "petal-labs/listed-old", now - 40 * 86_400);
        let listed = s.feed.join("index/li/st/listed-old.json");
        fs::create_dir_all(listed.parent().unwrap()).unwrap();
        fs::write(&listed, b"{}\n").unwrap();
        let run = || {
            registry(
                &s.base,
                &[
                    "expired-claims",
                    "--feed",
                    s.feed.to_str().unwrap(),
                    "--registrations",
                    s.regs.to_str().unwrap(),
                ],
            )
        };
        let out = run();
        assert!(out.status.success(), "{}", stderr(&out));
        assert_eq!(stdout(&out), "[\"stale-one\"]\n");

        fs::remove_file(s.regs.join("stale-one.json")).unwrap();
        let out = run();
        assert!(out.status.success(), "{}", stderr(&out));
        assert_eq!(stdout(&out), "[]\n");

        // A malformed claim fails the command rather than being skipped silently.
        fs::write(s.regs.join("broken.json"), b"{}\n").unwrap();
        let out = run();
        assert!(!out.status.success());
        assert!(stdout(&out).is_empty(), "{}", stdout(&out));
        fs::remove_dir_all(&s.base).unwrap();
    }

    // Registry dependencies (#33): `nonleaf` depends on the registry package `leafpkg`.
    // Feeds are fixture feeds trusted through the debug-only `TROUT_REGISTRY_ANCHOR_DIR`;
    // no test touches the network.

    const LEAF: &str = "leafpkg";
    const NONLEAF: &str = "nonleaf";
    const LEAF_SRC: &str = "pub fn base() -> i64 {\n    41\n}\n";
    const LEAF_NET_SRC: &str = "pub fn base() -> i64 ! Net {\n    41\n}\n";
    const NONLEAF_SRC: &str = "use leafpkg\n\npub fn top() -> i64 {\n    leafpkg::base() + 1\n}\n";
    /// A local port that refuses connections: an origin that fails if it is ever used.
    const DEAD_ORIGIN: &str = "https://127.0.0.1:9/";

    /// The anchor override exists only in debug builds of `trout`.
    fn skip_in_release(test: &str) -> bool {
        if cfg!(debug_assertions) {
            return false;
        }
        eprintln!("SKIPPED {test}: fixture roots need the debug-only TROUT_REGISTRY_ANCHOR_DIR");
        true
    }

    fn far() -> i64 {
        SystemClock.now() + 365 * 86_400
    }

    /// Re-signs `registry.json` for the current root, expiring a year from now.
    fn sign_registry_doc(f: &mut Fixture) {
        f.registry_generation += 1;
        let doc = RegistryDoc {
            registry_id: "trout:public".into(),
            generation: f.registry_generation,
            expires: far(),
            protocol: 1,
            root_version: f.root.version,
            blob_routes: BTreeMap::new(),
        };
        let bytes = doc.to_bytes();
        f.files.insert(
            "registry.json.sig".into(),
            sign_doc(&bytes, &[&f.index_key]),
        );
        f.files.insert("registry.json".into(), bytes);
    }

    /// Publishes `leafpkg` `version` (a real package archive whose record declares
    /// `effects`) into `f`, and returns the record's SHA-256.
    fn publish_leaf(f: &mut Fixture, version: &str, src: &str, effects: &[&str]) -> String {
        f.set_owners(
            LEAF,
            vec![Authorization {
                kind: IdentityKind::Uri,
                identity: workflow_identity(&format!("petal-labs/{LEAF}"), "v*"),
                issuer: GITHUB_ISSUER.into(),
                not_before: registered_at(),
                not_after: None,
            }],
        );
        let root = format!("{LEAF}-{version}");
        let entries = vec![
            ArchiveEntry {
                path: "src/lib.tr".into(),
                contents: src.as_bytes().to_vec(),
            },
            ArchiveEntry {
                path: "trout.toml".into(),
                contents: format!(
                    "[package]\nname = \"{LEAF}\"\nversion = \"{version}\"\nentry = \"src/lib.tr\"\n"
                )
                .into_bytes(),
            },
        ];
        let archive = write_tar(&root, &entries).unwrap();
        let tree_dir = scratch("leaf-tree");
        extract_tar(&archive, &root, &ArchiveLimits::DEFAULT, &tree_dir).unwrap();
        let mut record = f.record(LEAF, version, &[], &archive);
        record.source_tree_hash = compute_tree_merkle_hash(&tree_dir).unwrap();
        fs::remove_dir_all(&tree_dir).unwrap();
        record.effects = effects.iter().map(|e| e.to_string()).collect();
        record.ffi = vec![];
        record.unverified = vec![];
        let spec = BundleSpec::new(
            &workflow_identity(&format!("petal-labs/{LEAF}"), &format!("v{version}")),
            signed_at(),
        );
        let sha = f.publish_with(record, &archive, &spec);
        f.write_index(LEAF, far());
        sha
    }

    /// What admission's feed holds of `leafpkg` 1.0.0.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Leaf {
        Admitted,
        Missing,
        YankedOnly,
        Revoked,
        /// Listed, but its version list has expired: the index's feed is stale.
        Expired,
    }

    /// A registry setup for `nonleaf`: admission's feed (`s.feed`) holds `leafpkg` as
    /// `leaf` says; `publisher_feed` always holds `leafpkg` 1.0.0 admitted; `anchor` holds
    /// the fixture's root 1.
    struct DepSetup {
        s: Setup,
        publisher_feed: PathBuf,
        anchor: PathBuf,
    }

    fn dep_setup(label: &str, leaf: Leaf, leaf_src: &str, leaf_effects: &[&str]) -> DepSetup {
        let mut f = public_fixture();
        sign_registry_doc(&mut f);
        let mut s = Setup::with_fixture(label, f);
        s.register(NONLEAF, REPO);
        let anchor = s.base.join("anchor");
        fs::create_dir_all(&anchor).unwrap();
        let (root, sig) = s.fixture.root_bytes(1);
        fs::write(anchor.join("1.root.json"), root).unwrap();
        fs::write(anchor.join("1.root.json.sig"), sig).unwrap();

        let record_sha = publish_leaf(&mut s.fixture, "1.0.0", leaf_src, leaf_effects);
        let publisher_feed = s.base.join("publisher-feed");
        s.fixture.write_to(&publisher_feed).unwrap();
        match leaf {
            Leaf::Missing => {}
            Leaf::Admitted => s.fixture.write_to(&s.feed).unwrap(),
            Leaf::YankedOnly => {
                s.fixture.yank(LEAF, "1.0.0", Some("superseded"), true);
                s.fixture.write_index(LEAF, far());
                s.fixture.write_to(&s.feed).unwrap();
            }
            Leaf::Revoked => {
                s.fixture.revoke(LEAF, "1.0.0", &record_sha, "compromised");
                sign_registry_doc(&mut s.fixture);
                s.fixture.write_to(&s.feed).unwrap();
            }
            Leaf::Expired => {
                s.fixture.write_index(LEAF, SystemClock.now() - 60);
                s.fixture.write_to(&s.feed).unwrap();
            }
        }
        DepSetup {
            s,
            publisher_feed,
            anchor,
        }
    }

    /// The `nonleaf` package source, depending on `leafpkg` with `dep_spec`.
    fn write_nonleaf(dir: &Path, dep_spec: &str) {
        write_package(
            dir,
            &format!("[dependencies]\n{LEAF} = {dep_spec}\n"),
            NONLEAF_SRC,
        );
    }

    /// `nonleaf` with only a registry dev-dependency on `leafpkg`.
    const DEV_ONLY: (&str, &str) = (
        "[dev-dependencies]\nleafpkg = \"^1.0.0\"\n",
        "pub fn top() -> i64 {\n    42\n}\n",
    );

    /// A `nonleaf` package with the dependency tables `deps` and `src/lib.tr` `src`.
    fn write_package(dir: &Path, deps: &str, src: &str) {
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("trout.toml"),
            format!(
                "[package]\nname = \"{NONLEAF}\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n\n{deps}"
            ),
        )
        .unwrap();
        fs::write(dir.join("src/lib.tr"), src).unwrap();
    }

    /// Runs `trout publish args` in `dir` against `feed`, with a fresh cache.
    fn publish_against(d: &DepSetup, dir: &Path, feed: &Path, args: &[&str]) -> Output {
        Command::new(trout_bin())
            .arg("publish")
            .args(args)
            .current_dir(dir)
            .env("TROUT_REGISTRY_ORIGIN", feed)
            .env("TROUT_REGISTRY_ANCHOR_DIR", &d.anchor)
            .env("TROUT_CACHE_DIR", scratch("publish-cache"))
            .output()
            .expect("run trout publish")
    }

    /// `trout publish --dry-run --out dist` of `nonleaf` against the publisher's feed;
    /// returns the record and archive bytes.
    fn nonleaf_release(d: &DepSetup) -> (Vec<u8>, Vec<u8>) {
        let deps = format!("[dependencies]\n{LEAF} = \"^1.0.0\"\n");
        release_of(d, &deps, NONLEAF_SRC)
    }

    /// [`nonleaf_release`] for a package with dependency tables `deps` and source `src`.
    fn release_of(d: &DepSetup, deps: &str, src: &str) -> (Vec<u8>, Vec<u8>) {
        let pkg = d.s.base.join(NONLEAF);
        write_package(&pkg, deps, src);
        let dist = d.s.base.join("dist");
        let out = publish_against(
            d,
            &pkg,
            &d.publisher_feed,
            &["--dry-run", "--out", dist.to_str().unwrap()],
        );
        assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
        (
            fs::read(dist.join(format!("{NONLEAF}-0.1.0.record.json"))).unwrap(),
            fs::read(dist.join(format!("{NONLEAF}-0.1.0.tar"))).unwrap(),
        )
    }

    /// Signs the `nonleaf` release and runs `trout registry admit` on it with `gates` and
    /// `origin` as `TROUT_REGISTRY_ORIGIN`, with a fresh `TROUT_CACHE_DIR` (returned).
    fn admit_nonleaf(d: &mut DepSetup, gates: &str, origin: &str) -> (Output, PathBuf) {
        let (record, archive) = nonleaf_release(d);
        let cache = scratch("admit-cache");
        let out = admit_release(d, &record, &archive, gates, origin, &cache);
        (out, cache)
    }

    /// Signs `record` (for `archive`) and runs `trout registry admit` on it with `gates`,
    /// `origin` as `TROUT_REGISTRY_ORIGIN` and `cache` as `TROUT_CACHE_DIR`.
    fn admit_release(
        d: &mut DepSetup,
        record: &[u8],
        archive: &[u8],
        gates: &str,
        origin: &str,
        cache: &Path,
    ) -> Output {
        let files = d.s.sign(&d.s.base.join("rel"), record, archive, "v0.1.0");
        Command::new(trout_bin())
            .args([
                "registry",
                "admit",
                "--feed",
                d.s.feed.to_str().unwrap(),
                "--registrations",
                d.s.regs.to_str().unwrap(),
                "--record",
                &files[0],
                "--bundle",
                &files[1],
                "--archive",
                &files[2],
                "--tag",
                "v0.1.0",
                "--gates",
                gates,
            ])
            .env("TROUT_REGISTRY_ORIGIN", origin)
            .env("TROUT_REGISTRY_ANCHOR_DIR", &d.anchor)
            .env("TROUT_CACHE_DIR", cache)
            .current_dir(&d.s.base)
            .output()
            .unwrap()
    }

    /// `archive` (the `nonleaf` release) with its `trout.toml` changed by `edit`, and
    /// `record` updated to the new archive's digest and size.
    fn repacked(
        record: &[u8],
        archive: &[u8],
        edit: impl Fn(&str) -> String,
    ) -> (Vec<u8>, Vec<u8>) {
        let root = format!("{NONLEAF}-0.1.0");
        let dir = scratch("repack");
        extract_tar(archive, &root, &ArchiveLimits::DEFAULT, &dir).unwrap();
        let toml = edit(&fs::read_to_string(dir.join("trout.toml")).unwrap());
        let entries = vec![
            ArchiveEntry {
                path: "src/lib.tr".into(),
                contents: fs::read(dir.join("src/lib.tr")).unwrap(),
            },
            ArchiveEntry {
                path: "trout.toml".into(),
                contents: toml.into_bytes(),
            },
        ];
        fs::remove_dir_all(&dir).unwrap();
        let archive = write_tar(&root, &entries).unwrap();
        let mut record = ReleaseRecord::parse(record).unwrap();
        record.archive = Blob {
            sha256: trout_kernel::sha256_hex(&archive),
            size: archive.len() as u64,
        };
        (record.to_bytes(), archive)
    }

    /// Every file under `dir` with its bytes.
    fn tree_snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut out = BTreeMap::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for entry in fs::read_dir(&d).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    out.insert(path.clone(), Vec::new());
                    stack.push(path);
                } else {
                    out.insert(path.clone(), fs::read(&path).unwrap());
                }
            }
        }
        out
    }

    #[test]
    fn dry_run_with_registry_dep_passes() {
        if skip_in_release("dry_run_with_registry_dep_passes")
            || skip_without_cvc5("dry_run_with_registry_dep_passes")
        {
            return;
        }
        let d = dep_setup("dep-dry-run", Leaf::Admitted, LEAF_SRC, &[]);
        let pkg = d.s.base.join(NONLEAF);
        write_nonleaf(&pkg, "\"^1.0.0\"");
        let out = publish_against(&d, &pkg, &d.publisher_feed, &["--dry-run", "--json"]);
        assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
        let report = json_of(&out);
        for g in ["fmt", "check", "verify", "test"] {
            assert_eq!(gate(&report, g), Some(true), "{g}: {}", stdout(&out));
        }
        assert!(!pkg.join("trout.lock").exists(), "the working copy changed");
        fs::remove_dir_all(&d.s.base).unwrap();
    }

    #[test]
    fn record_lists_registry_dependency() {
        if skip_in_release("record_lists_registry_dependency")
            || skip_without_cvc5("record_lists_registry_dependency")
        {
            return;
        }
        let d = dep_setup("dep-record", Leaf::Admitted, LEAF_SRC, &[]);
        let (record, archive) = nonleaf_release(&d);
        let record = ReleaseRecord::parse(&record).unwrap();
        assert_eq!(
            record.dependencies,
            vec![Dependency {
                registry_id: "trout:public".into(),
                name: LEAF.into(),
                req: "^1.0.0".into(),
            }]
        );
        // Own code only: `nonleaf` declares no effect of its own.
        assert!(record.effects.is_empty(), "{:?}", record.effects);

        // The archived `trout.toml` keeps it as a registry dependency.
        let dir = scratch("dep-record-archive");
        extract_tar(
            &archive,
            &format!("{NONLEAF}-0.1.0"),
            &ArchiveLimits::DEFAULT,
            &dir,
        )
        .unwrap();
        let manifest =
            TroutManifest::parse_toml(&fs::read_to_string(dir.join("trout.toml")).unwrap())
                .unwrap();
        let dep = &manifest.dependencies[LEAF];
        assert_eq!(
            dep.source,
            DependencySource::Registry {
                registry_id: "trout:public".into()
            }
        );
        assert_eq!(dep.version.as_deref(), Some("^1.0.0"));
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&d.s.base).unwrap();
    }

    /// A dependency the configured origin does not list fails the check gate.
    #[test]
    fn dry_run_unlisted_registry_dep_fails_check() {
        if skip_in_release("dry_run_unlisted_registry_dep_fails_check") {
            return;
        }
        let d = dep_setup("dep-unlisted", Leaf::Missing, LEAF_SRC, &[]);
        let pkg = d.s.base.join(NONLEAF);
        write_nonleaf(&pkg, "\"^1.0.0\"");
        let out = publish_against(&d, &pkg, &d.s.feed, &["--dry-run", "--json"]);
        assert_eq!(out.status.code(), Some(1), "{}", stdout(&out));
        let report = json_of(&out);
        assert_eq!(gate(&report, "check"), Some(false));
        // `fmt` runs before the dependencies are resolved, so it is reported anyway.
        assert_eq!(gate(&report, "fmt"), Some(true));
        let errors = json_strings(&report, "errors").join("\n");
        assert!(errors.contains(&format!("`{LEAF}`")), "{errors}");
        assert!(!errors.contains("(#33)"), "{errors}");
        fs::remove_dir_all(&d.s.base).unwrap();
    }

    /// A dependency needing a grant the publisher's own `trout.toml` lacks fails the
    /// gates with the grant review; it never prompts.
    #[test]
    fn dry_run_missing_grant_fails_with_review() {
        if skip_in_release("dry_run_missing_grant_fails_with_review") {
            return;
        }
        let d = dep_setup("dep-grant", Leaf::Admitted, LEAF_NET_SRC, &["Net"]);
        let pkg = d.s.base.join(NONLEAF);
        write_nonleaf(&pkg, "\"^1.0.0\"");
        let out = publish_against(&d, &pkg, &d.publisher_feed, &["--dry-run"]);
        assert_eq!(out.status.code(), Some(1), "{}", stdout(&out));
        let all = format!("{}{}", stdout(&out), stderr(&out));
        assert!(all.contains("E0179"), "{all}");
        assert!(all.contains("effects: Net"), "{all}");
        assert!(all.contains(&format!("--allow {LEAF}:Net")), "{all}");
        fs::remove_dir_all(&d.s.base).unwrap();
    }

    #[test]
    fn admit_b_after_c_admitted() {
        if skip_in_release("admit_b_after_c_admitted")
            || skip_without_cvc5("admit_b_after_c_admitted")
        {
            return;
        }
        let mut d = dep_setup("dep-admit", Leaf::Admitted, LEAF_SRC, &[]);
        let (out, _) = admit_nonleaf(&mut d, "static", "");
        assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
        assert_eq!(verdict_str(&out, "status"), "admitted");
        let (out, _) = admit_nonleaf(&mut d, "test", "");
        assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
        assert_eq!(verdict_str(&out, "status"), "admitted");
        fs::remove_dir_all(&d.s.base).unwrap();
    }

    fn assert_rejected_naming_leaf(out: &Output, why: &str) {
        assert_eq!(
            out.status.code(),
            Some(1),
            "{why}: {}\n{}",
            stdout(out),
            stderr(out)
        );
        assert_eq!(verdict_str(out, "status"), "rejected", "{why}");
        let errors = verdict_errors(out);
        assert!(errors.contains(LEAF), "{why}: {errors}");
    }

    #[test]
    fn admit_b_rejected_while_c_missing() {
        if skip_in_release("admit_b_rejected_while_c_missing")
            || skip_without_cvc5("admit_b_rejected_while_c_missing")
        {
            return;
        }
        let mut d = dep_setup("dep-missing", Leaf::Missing, LEAF_SRC, &[]);
        let (out, _) = admit_nonleaf(&mut d, "static", "");
        assert_rejected_naming_leaf(&out, "missing");
        fs::remove_dir_all(&d.s.base).unwrap();
    }

    #[test]
    fn admit_b_rejected_when_c_only_yanked() {
        if skip_in_release("admit_b_rejected_when_c_only_yanked")
            || skip_without_cvc5("admit_b_rejected_when_c_only_yanked")
        {
            return;
        }
        let mut d = dep_setup("dep-yanked", Leaf::YankedOnly, LEAF_SRC, &[]);
        let (out, _) = admit_nonleaf(&mut d, "static", "");
        assert_rejected_naming_leaf(&out, "yanked");
        assert!(
            verdict_errors(&out).contains("yanked"),
            "{}",
            verdict_errors(&out)
        );
        fs::remove_dir_all(&d.s.base).unwrap();
    }

    #[test]
    fn admit_b_rejected_when_c_revoked() {
        if skip_in_release("admit_b_rejected_when_c_revoked")
            || skip_without_cvc5("admit_b_rejected_when_c_revoked")
        {
            return;
        }
        let mut d = dep_setup("dep-revoked", Leaf::Revoked, LEAF_SRC, &[]);
        let (out, _) = admit_nonleaf(&mut d, "static", "");
        assert_rejected_naming_leaf(&out, "revoked");
        assert!(
            verdict_errors(&out).contains("revoked"),
            "{}",
            verdict_errors(&out)
        );
        fs::remove_dir_all(&d.s.base).unwrap();
    }

    /// A dependency resolution that fails on this machine (here: an unreadable trust
    /// anchor) is not the release's fault: exit 3, `status: error`.
    #[test]
    fn admit_exits_3_when_dependency_resolution_cannot_decide() {
        if skip_in_release("admit_exits_3_when_dependency_resolution_cannot_decide")
            || skip_without_cvc5("admit_exits_3_when_dependency_resolution_cannot_decide")
        {
            return;
        }
        let mut d = dep_setup("dep-undecided", Leaf::Admitted, LEAF_SRC, &[]);
        let (record, archive) = nonleaf_release(&d);
        fs::remove_file(d.anchor.join("1.root.json")).unwrap();
        let files = d.s.sign(&d.s.base.join("rel"), &record, &archive, "v0.1.0");
        let out = Command::new(trout_bin())
            .args([
                "registry",
                "admit",
                "--feed",
                d.s.feed.to_str().unwrap(),
                "--registrations",
                d.s.regs.to_str().unwrap(),
                "--record",
                &files[0],
                "--bundle",
                &files[1],
                "--archive",
                &files[2],
                "--tag",
                "v0.1.0",
                "--gates",
                "static",
            ])
            .env("TROUT_REGISTRY_ANCHOR_DIR", &d.anchor)
            .current_dir(&d.s.base)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
        assert_eq!(verdict_str(&out, "status"), "error");
        assert!(
            verdict_errors(&out).contains("E0518"),
            "{}",
            verdict_errors(&out)
        );
        fs::remove_dir_all(&d.s.base).unwrap();
    }

    /// Admission resolves from `--feed` only: an origin that refuses every connection is
    /// never used, and the configured cache is left byte for byte as it was.
    #[test]
    fn admit_uses_no_network() {
        if skip_in_release("admit_uses_no_network") || skip_without_cvc5("admit_uses_no_network") {
            return;
        }
        let mut d = dep_setup("dep-no-network", Leaf::Admitted, LEAF_SRC, &[]);
        let (record, archive) = nonleaf_release(&d);
        let cache = scratch("admit-cache-populated");
        fs::create_dir_all(cache.join("registry/trout-public")).unwrap();
        fs::write(cache.join("registry/trout-public/marker"), b"keep").unwrap();
        fs::write(cache.join("other.bin"), [0u8, 1, 2]).unwrap();
        let before = tree_snapshot(&cache);
        for gates in ["static", "test"] {
            let out = admit_release(&mut d, &record, &archive, gates, DEAD_ORIGIN, &cache);
            assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
            assert_eq!(verdict_str(&out, "status"), "admitted");
            assert_eq!(
                tree_snapshot(&cache),
                before,
                "{gates}: the configured cache changed"
            );
        }
        fs::remove_dir_all(&cache).unwrap();
        fs::remove_dir_all(&d.s.base).unwrap();
    }

    /// An archive with a `git` dev-dependency or a `[workspace]` table is rejected before
    /// any resolver runs, so admission never fetches it.
    #[test]
    fn admit_rejects_git_dev_dependency_and_workspace_table() {
        if skip_in_release("admit_rejects_git_dev_dependency_and_workspace_table") {
            return;
        }
        let mut d = dep_setup("dep-git-dev", Leaf::Admitted, LEAF_SRC, &[]);
        let (record, archive) = nonleaf_release(&d);
        type Edit = fn(&str) -> String;
        let cases: [(&str, Edit, &str); 2] = [
            (
                "git dev-dependency",
                |t| {
                    format!(
                        "{t}\n[dev-dependencies]\nremote = {{ git = \"{DEAD_ORIGIN}remote.git\", tag = \"v1.0.0\" }}\n"
                    )
                },
                "`remote`",
            ),
            (
                "workspace table",
                |t| format!("{t}\n[workspace]\nmembers = []\n"),
                "[workspace]",
            ),
        ];
        for (why, edit, named) in cases {
            let (record, archive) = repacked(&record, &archive, edit);
            let cache = scratch("admit-cache");
            let out = admit_release(&mut d, &record, &archive, "static", DEAD_ORIGIN, &cache);
            assert_eq!(out.status.code(), Some(1), "{why}: {}", stderr(&out));
            assert_eq!(verdict_str(&out, "status"), "rejected", "{why}");
            let errors = verdict_errors(&out);
            assert!(errors.contains(named), "{why}: {errors}");
            assert!(
                json_obj_get(&json_of(&out), "gate_results") == Some(&JsonVal::Null),
                "{why}: a gate ran"
            );
        }
        fs::remove_dir_all(&d.s.base).unwrap();
    }

    /// A record whose `dependencies` disagree with the archive manifest is rejected (E0520).
    #[test]
    fn admit_rejects_record_dependencies_unlike_the_archive() {
        if skip_in_release("admit_rejects_record_dependencies_unlike_the_archive")
            || skip_without_cvc5("admit_rejects_record_dependencies_unlike_the_archive")
        {
            return;
        }
        let mut d = dep_setup("dep-edges", Leaf::Admitted, LEAF_SRC, &[]);
        let (record, archive) = nonleaf_release(&d);
        let mut changed = ReleaseRecord::parse(&record).unwrap();
        changed.dependencies[0].req = "^1.1.0".into();
        let cache = scratch("admit-cache");
        let out = admit_release(&mut d, &changed.to_bytes(), &archive, "static", "", &cache);
        assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
        assert_eq!(verdict_str(&out, "status"), "rejected");
        let errors = verdict_errors(&out);
        assert!(errors.contains("E0520"), "{errors}");
        assert!(errors.contains("`dependencies`"), "{errors}");
        fs::remove_dir_all(&d.s.base).unwrap();
    }

    /// A dependency whose version list in the index's feed has expired is the index's
    /// problem, not the release's: exit 3.
    #[test]
    fn admit_exits_3_when_the_feed_is_stale() {
        if skip_in_release("admit_exits_3_when_the_feed_is_stale")
            || skip_without_cvc5("admit_exits_3_when_the_feed_is_stale")
        {
            return;
        }
        let mut d = dep_setup("dep-stale", Leaf::Expired, LEAF_SRC, &[]);
        let (out, _) = admit_nonleaf(&mut d, "static", "");
        assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
        assert_eq!(verdict_str(&out, "status"), "error");
        assert!(
            verdict_errors(&out).contains("E0507"),
            "{}",
            verdict_errors(&out)
        );
        assert!(
            verdict_errors(&out).contains("the index's feed could not be used: "),
            "{}",
            verdict_errors(&out)
        );
        assert!(
            !verdict_errors(&out).contains("could not reach the registry"),
            "{}",
            verdict_errors(&out)
        );
        fs::remove_dir_all(&d.s.base).unwrap();
    }

    /// A registry dev-dependency is resolved for the test gate, from the feed in admission
    /// and from the configured origin (with an empty cache) in a dry run.
    #[test]
    fn registry_dev_dependency_reaches_the_test_gate() {
        if skip_in_release("registry_dev_dependency_reaches_the_test_gate")
            || skip_without_cvc5("registry_dev_dependency_reaches_the_test_gate")
        {
            return;
        }
        let mut d = dep_setup("dep-dev", Leaf::Admitted, LEAF_SRC, &[]);
        let pkg = d.s.base.join("dev-pkg");
        write_package(&pkg, DEV_ONLY.0, DEV_ONLY.1);
        let out = publish_against(&d, &pkg, &d.publisher_feed, &["--dry-run", "--json"]);
        assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
        assert_eq!(gate(&json_of(&out), "test"), Some(true));

        let (record, archive) = release_of(&d, DEV_ONLY.0, DEV_ONLY.1);
        let cache = scratch("admit-cache");
        let out = admit_release(&mut d, &record, &archive, "test", "", &cache);
        assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
        assert_eq!(verdict_str(&out, "status"), "admitted");
        fs::remove_dir_all(&d.s.base).unwrap();
    }

    /// A dry run that cannot reach the registry says so; it is not a failed check gate.
    #[test]
    fn dry_run_unreachable_registry_is_reported_as_such() {
        if skip_in_release("dry_run_unreachable_registry_is_reported_as_such") {
            return;
        }
        let d = dep_setup("dep-unreachable", Leaf::Admitted, LEAF_SRC, &[]);
        let pkg = d.s.base.join(NONLEAF);
        write_nonleaf(&pkg, "\"^1.0.0\"");
        let out = publish_against(&d, &pkg, Path::new(DEAD_ORIGIN), &["--dry-run", "--json"]);
        assert_eq!(out.status.code(), Some(1), "{}", stdout(&out));
        let report = json_of(&out);
        assert_eq!(gate(&report, "check"), None);
        let errors = json_strings(&report, "errors").join("\n");
        assert!(
            errors.contains("could not reach the registry: "),
            "{errors}"
        );
        fs::remove_dir_all(&d.s.base).unwrap();
    }
}

fn json_strings(report: &JsonVal, key: &str) -> Vec<String> {
    let Some(JsonVal::Array(items)) = json_obj_get(report, key) else {
        panic!("`{key}` is not a list")
    };
    items
        .iter()
        .map(|i| json_str(i).expect("string").to_string())
        .collect()
}

/// `own_surface` on a source package equals the effects, ffi and unverified lists that
/// `trout publish --dry-run --json` derives from the staged archive.
fn assert_own_surface_matches_publish(dir: &Path) {
    let out = publish(dir, &["--dry-run", "--json"]);
    let report = json_of(&out);
    assert_eq!(gate(&report, "check"), Some(true), "{}", stdout(&out));
    assert_eq!(gate(&report, "verify"), Some(true), "{}", stdout(&out));
    let surface = trout_registry::summary::own_surface(dir).expect("own surface");
    assert_eq!(surface.effects, json_strings(&report, "effects"));
    assert_eq!(surface.ffi, json_strings(&report, "ffi"));
    assert_eq!(surface.unverified, json_strings(&report, "unverified"));
}

#[test]
fn own_surface_matches_publish_summary() {
    if skip_without_cvc5("own_surface_matches_publish_summary") {
        return;
    }
    assert_own_surface_matches_publish(&package("surface-plain"));
    assert_own_surface_matches_publish(&package_with(
        "surface-trusted-extern",
        "\n[trust]\npackages = [\"trust-demo\"]\n",
        "trusted extern \"C\" {
    fn native_hook(x: i64) -> i64 ! FFI
      req x >= 0
      ens ret >= 0
}

pub fn add(a: i64, b: i64) -> i64 {
    a + b
}
",
    ));
    let unverified = package_with("surface-unverified", "", UNVERIFIED_LIB);
    assert_own_surface_matches_publish(&unverified);
    let surface = trout_registry::summary::own_surface(&unverified).unwrap();
    assert_eq!(surface.unverified, vec!["raw".to_string()]);
}
