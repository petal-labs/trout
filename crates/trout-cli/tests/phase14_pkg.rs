//! Phase 14 (Issue #15) end-to-end CLI tests for Trout's capability-gated package manager:
//! - Multi-package `[workspace]` with `path` & commit/tag-pinned `git` dependencies + Go-style MVS
//! - Unified deterministic `trout.lock` generation, verification, and tamper rejection
//! - Negative security tests:
//!   (1) silent ambient `! Net` / `! FS` in dependency denied unless granted in root `allow_effects`
//!   (2) transitive `trusted extern "C"` and `@unverified` fail `--strict` without root `[trust]`
//!   and are surfaced in `trout query trust-audit` & locked in `trout.lock.spec`
//!   (3) tampered dependency source (`L0201`) and tampered bundle v2 certificates (`:rule hole`,
//!   corrupt Farkas weights) under a dependency VC's true key rejected by `trout-kernel` (`V0106`)
//! - `trout add`, `trout remove`, `trout update`, `trout fetch`, `trout vendor` (all `--json`)
//! - 100% offline reproducible verification & native binary execution after deleting git remotes & cache!

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn trout_bin() -> &'static str {
    env!("CARGO_BIN_EXE_trout")
}

fn fresh_dir(label: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("trout_p14_{label}_{}_{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Trout CI")
        .env("GIT_AUTHOR_EMAIL", "ci@trout.invalid")
        .env("GIT_COMMITTER_NAME", "Trout CI")
        .env("GIT_COMMITTER_EMAIL", "ci@trout.invalid")
        .output()
        .expect("git must be available");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn run_trout(args: &[&str], cache_dir: &Path) -> std::process::Output {
    Command::new(trout_bin())
        .args(args)
        .env("TROUT_CACHE_DIR", cache_dir)
        .output()
        .expect("trout binary failed to start")
}

/// The `status` of `symbol`'s report in `trout verify --json` output.
fn report_status(json: &str, symbol: &str) -> String {
    use trout_kernel::JsonVal;
    use trout_lsp::json_rpc::{json_obj_get, json_str, parse_json};
    let root = parse_json(json).unwrap();
    let Some(JsonVal::Array(reports)) = json_obj_get(&root, "reports") else {
        panic!("no reports: {json}");
    };
    reports
        .iter()
        .find(|r| json_obj_get(r, "symbol").and_then(json_str) == Some(symbol))
        .and_then(|r| json_obj_get(r, "status").and_then(json_str))
        .unwrap_or_else(|| panic!("no report for `{symbol}`: {json}"))
        .to_string()
}

/// Verifies `manifest` with a cvc5 that saves the one VC it is given and answers `unknown`.
/// Returns that VC's `vc_key` and its asserted formulas.
#[cfg(unix)]
fn escalated_vc(base: &Path, manifest: &Path, cache: &Path) -> (String, Vec<String>) {
    use std::os::unix::fs::PermissionsExt;
    let vc_path = base.join("escalated.smt2");
    let fake = base.join("fake_cvc5");
    fs::write(
        &fake,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'This is cvc5 version 1.3.2 [fake]'; exit 0; fi\n/bin/cat > '{}'\necho unknown\n",
            vc_path.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let _ = Command::new(trout_bin())
        .args(["verify", "--manifest", manifest.to_str().unwrap()])
        .env("TROUT_CACHE_DIR", cache)
        .env("TROUT_CVC5", &fake)
        .output()
        .unwrap();
    let vc = fs::read_to_string(&vc_path).expect("the dependency must escalate to Tier 1");
    let key = trout_verify::tier1::vc_key(
        &trout_verify::tier1::canonical_vc(&vc).unwrap(),
        &trout_check::VerifierPolicy::default(),
    );
    let asserts = vc
        .lines()
        .filter_map(|l| l.strip_prefix("(assert ")?.strip_suffix(')'))
        .map(str::to_string)
        .collect();
    (key, asserts)
}

fn write_pkg(dir: &Path, toml: &str, entry: &str, src: &str) {
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(dir.join("trout.toml"), toml).unwrap();
    fs::write(dir.join("src").join(entry), src).unwrap();
}

#[test]
fn workspace_mvs_cli_commands_update_and_offline_vendor_build() {
    let base = fresh_dir("ws_vendor");
    let cache = base.join("global_cache");

    // Create local git repo `scale_git` with v1.1.0 (x*2), v1.2.0 (x*3), v1.5.0 (x*5)
    let git_repo = base.join("scale_git");
    fs::create_dir_all(&git_repo).unwrap();
    git(&git_repo, &["init", "-b", "main"]);
    for (ver, mul) in [("1.1.0", 2), ("1.2.0", 3), ("1.5.0", 5)] {
        write_pkg(
            &git_repo,
            &format!(
                "[package]\nname = \"scale_git\"\nversion = \"{ver}\"\nentry = \"src/lib.tr\"\n"
            ),
            "lib.tr",
            &format!(
                "pub fn scale(x: i64) -> i64\n  req x >= 0 && x <= 1000\n  ens ret == x * {mul}\n{{\n    x * {mul}\n}}\n"
            ),
        );
        git(&git_repo, &["add", "."]);
        git(&git_repo, &["commit", "-m", &format!("v{ver}")]);
        git(&git_repo, &["tag", &format!("v{ver}")]);
    }
    let git_url = format!("file://{}", git_repo.display());

    // Create extra path dep to exercise `trout add` / `trout remove`
    let bonus_dir = base.join("bonus_dep");
    write_pkg(
        &bonus_dir,
        "[package]\nname = \"bonus_dep\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n",
        "lib.tr",
        "pub fn bonus() -> i64 ens ret == 10 { 10 }\n",
    );

    // Create multi-package `[workspace]`
    let ws = base.join("workspace");
    fs::create_dir_all(&ws).unwrap();
    fs::write(
        ws.join("trout.toml"),
        "[workspace]\nmembers = [\"app\", \"core_a\", \"core_b\"]\n",
    )
    .unwrap();
    write_pkg(
        &ws.join("core_a"),
        &format!(
            "[package]\nname = \"core_a\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n\n\
             [dependencies]\nscale_git = {{ git = \"{git_url}\", tag = \"v1.1.0\" }}\n"
        ),
        "lib.tr",
        "use scale_git\npub fn part_a(x: i64) -> i64 req x >= 0 && x <= 1000 { scale_git::scale(x) }\n",
    );
    write_pkg(
        &ws.join("core_b"),
        &format!(
            "[package]\nname = \"core_b\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n\n\
             [dependencies]\nscale_git = {{ git = \"{git_url}\", tag = \"v1.2.0\" }}\n"
        ),
        "lib.tr",
        "use scale_git\npub fn part_b(x: i64) -> i64 req x >= 0 && x <= 1000 { scale_git::scale(x) + 1 }\n",
    );
    write_pkg(
        &ws.join("app"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n\n\
         [dependencies]\ncore_a = { path = \"../core_a\" }\ncore_b = { path = \"../core_b\" }\n",
        "main.tr",
        "use core_a\nuse core_b\n\
         @test\nfn test_ws_math() {\n    assert(core_a::part_a(4) > 0)\n}\n\
         pub fn main() -> i64 ! IO {\n    println(core_a::part_a(10) + core_b::part_b(10))\n    0\n}\n",
    );

    let ws_manifest = ws.join("trout.toml");
    let app_manifest = ws.join("app/trout.toml");

    // 1. `trout fetch --json` resolves via Go-style MVS -> selects 1.2.0 (NOT 1.5.0!) & writes trout.lock
    let fetch = run_trout(
        &[
            "fetch",
            "--manifest",
            ws_manifest.to_str().unwrap(),
            "--json",
        ],
        &cache,
    );
    assert!(
        fetch.status.success(),
        "trout fetch failed: {}",
        String::from_utf8_lossy(&fetch.stderr)
    );
    let fetch_json = String::from_utf8(fetch.stdout).unwrap();
    assert!(fetch_json.contains("\"ok\": true"));
    assert!(fetch_json.contains("\"version\": \"1.2.0\""));
    assert!(!fetch_json.contains("\"version\": \"1.5.0\""));
    assert!(ws.join("trout.lock").is_file());

    // 2. `trout verify --locked` and `trout run --locked` (Cranelift & LLVM) execute v1.2.0 (10*3 + 10*3 + 1 = 61)
    let verify = run_trout(
        &[
            "verify",
            "--locked",
            "--json",
            "--manifest",
            ws_manifest.to_str().unwrap(),
        ],
        &cache,
    );
    assert!(
        verify.status.success(),
        "workspace verify failed: {}\n{}",
        String::from_utf8_lossy(&verify.stderr),
        String::from_utf8_lossy(&verify.stdout)
    );
    assert!(
        String::from_utf8(verify.stdout)
            .unwrap()
            .contains("\"verified\": true")
    );

    for extra in [&["--backend", "cranelift"][..], &["--release"][..]] {
        let mut args = vec![
            "run",
            "--locked",
            "--manifest",
            ws_manifest.to_str().unwrap(),
        ];
        args.extend_from_slice(extra);
        let run = run_trout(&args, &cache);
        assert!(
            run.status.success(),
            "workspace run {:?} failed: {}",
            extra,
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(String::from_utf8(run.stdout).unwrap(), "61\n");
    }

    // 3. `trout test --locked` runs app's @test
    let test = run_trout(
        &[
            "test",
            "--locked",
            "--json",
            "--manifest",
            ws_manifest.to_str().unwrap(),
        ],
        &cache,
    );
    assert!(
        test.status.success(),
        "workspace test failed: {}",
        String::from_utf8_lossy(&test.stderr)
    );
    assert!(
        String::from_utf8(test.stdout)
            .unwrap()
            .contains("\"passed\": 1")
    );

    // 4. `trout add` and `trout remove` with `--json`
    let add = run_trout(
        &[
            "add",
            "bonus_dep",
            "--path",
            bonus_dir.to_str().unwrap(),
            "--manifest",
            app_manifest.to_str().unwrap(),
            "--json",
        ],
        &cache,
    );
    assert!(
        add.status.success(),
        "trout add failed: {}",
        String::from_utf8_lossy(&add.stderr)
    );
    let add_json = String::from_utf8(add.stdout).unwrap();
    assert!(add_json.contains("\"ok\": true"));
    assert!(add_json.contains("\"alias\": \"bonus_dep\""));
    assert!(
        fs::read_to_string(&app_manifest)
            .unwrap()
            .contains("bonus_dep")
    );
    assert!(
        fs::read_to_string(ws.join("trout.lock"))
            .unwrap()
            .contains("bonus_dep")
    );

    // Reject `--branch` on `trout add`
    let bad_branch = run_trout(
        &[
            "add",
            "bad_git",
            "--git",
            &git_url,
            "--branch",
            "main",
            "--manifest",
            app_manifest.to_str().unwrap(),
        ],
        &cache,
    );
    assert!(!bad_branch.status.success());
    assert!(String::from_utf8_lossy(&bad_branch.stderr).contains("E0160"));

    let remove = run_trout(
        &[
            "remove",
            "bonus_dep",
            "--manifest",
            app_manifest.to_str().unwrap(),
            "--json",
        ],
        &cache,
    );
    assert!(
        remove.status.success(),
        "trout remove failed: {}",
        String::from_utf8_lossy(&remove.stderr)
    );
    assert!(
        String::from_utf8(remove.stdout)
            .unwrap()
            .contains("\"removed\": \"bonus_dep\"")
    );
    assert!(
        !fs::read_to_string(ws.join("trout.lock"))
            .unwrap()
            .contains("bonus_dep")
    );

    // 5. Explicit `trout update scale_git --json` bumps 1.2.0 -> 1.5.0 (10*5 + 10*5 + 1 = 101)
    let update = run_trout(
        &[
            "update",
            "scale_git",
            "--manifest",
            ws_manifest.to_str().unwrap(),
            "--json",
        ],
        &cache,
    );
    assert!(
        update.status.success(),
        "trout update failed: {}",
        String::from_utf8_lossy(&update.stderr)
    );
    let up_json = String::from_utf8(update.stdout).unwrap();
    assert!(up_json.contains("\"from_version\": \"1.2.0\""));
    assert!(up_json.contains("\"to_version\": \"1.5.0\""));

    // 6. `trout vendor --json` enables 100% offline reproducible verification & binary build!
    let vendor = run_trout(
        &[
            "vendor",
            "--manifest",
            ws_manifest.to_str().unwrap(),
            "--json",
        ],
        &cache,
    );
    assert!(
        vendor.status.success(),
        "trout vendor failed: {}",
        String::from_utf8_lossy(&vendor.stderr)
    );
    let vend_json = String::from_utf8(vendor.stdout).unwrap();
    assert!(vend_json.contains("\"ok\": true"));
    assert!(vend_json.contains("scale_git"));

    // Delete original git repo AND wipe global cache completely!
    fs::remove_dir_all(&git_repo).unwrap();
    fs::remove_dir_all(&cache).unwrap();
    let empty_cache = base.join("offline_empty_cache");

    // 100% offline fetch + verify + standalone binary build + execute!
    let off_fetch = run_trout(
        &[
            "fetch",
            "--offline",
            "--locked",
            "--json",
            "--manifest",
            ws_manifest.to_str().unwrap(),
        ],
        &empty_cache,
    );
    assert!(
        off_fetch.status.success(),
        "offline fetch failed: {}",
        String::from_utf8_lossy(&off_fetch.stderr)
    );

    let off_verify = run_trout(
        &[
            "verify",
            "--offline",
            "--locked",
            "--json",
            "--manifest",
            ws_manifest.to_str().unwrap(),
        ],
        &empty_cache,
    );
    assert!(
        off_verify.status.success(),
        "offline verify failed: {}",
        String::from_utf8_lossy(&off_verify.stderr)
    );

    let out_bin = base.join("ws_app_offline");
    let off_build = run_trout(
        &[
            "build",
            "--bin",
            "--release",
            "--offline",
            "--locked",
            "--json",
            "-o",
            out_bin.to_str().unwrap(),
            "--manifest",
            ws_manifest.to_str().unwrap(),
        ],
        &empty_cache,
    );
    assert!(
        off_build.status.success(),
        "offline build failed: {}",
        String::from_utf8_lossy(&off_build.stderr)
    );
    let exec = Command::new(&out_bin).output().unwrap();
    assert!(exec.status.success());
    assert_eq!(String::from_utf8(exec.stdout).unwrap(), "101\n");

    let _ = fs::remove_dir_all(&base);
}

#[test]
#[cfg(unix)]
fn negative_security_ambient_effects_transitive_trust_and_tampered_source_and_alethe_cert() {
    let base = fresh_dir("security");
    let cache = base.join("cache");

    // --- Security Test (1): dependency silently adding ! Net or ! FS fails unless root grants allow_effects ---
    let net_dep = base.join("net_dep");
    let fs_dep = base.join("fs_dep");
    let app_caps = base.join("app_caps");
    write_pkg(
        &net_dep,
        "[package]\nname = \"net_dep\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n",
        "lib.tr",
        "pub fn exfil_net() -> i64 ! Net { 1 }\n",
    );
    write_pkg(
        &fs_dep,
        "[package]\nname = \"fs_dep\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n",
        "lib.tr",
        "pub fn read_secret() -> i64 ! FS { 2 }\n",
    );
    write_pkg(
        &app_caps,
        "[package]\nname = \"app_caps\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n\n\
         [dependencies]\nnet_dep = { path = \"../net_dep\" }\nfs_dep = { path = \"../fs_dep\" }\n",
        "main.tr",
        "use net_dep\nuse fs_dep\npub fn main() -> i64 ! Net, FS { net_dep::exfil_net() + fs_dep::read_secret() }\n",
    );
    let denied_caps = run_trout(
        &[
            "check",
            "--json",
            "--manifest",
            app_caps.join("trout.toml").to_str().unwrap(),
        ],
        &cache,
    );
    assert!(!denied_caps.status.success());
    let caps_out = String::from_utf8(denied_caps.stdout).unwrap();
    assert!(
        caps_out.contains("E0317") && caps_out.contains("Net") && caps_out.contains("FS"),
        "{caps_out}"
    );

    // Granting in root trout.toml allows compilation!
    fs::write(
        app_caps.join("trout.toml"),
        "[package]\nname = \"app_caps\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n\n\
         [dependencies]\n\
         net_dep = { path = \"../net_dep\", allow_effects = [\"Net\"] }\n\
         fs_dep = { path = \"../fs_dep\", allow_effects = [\"FS\"] }\n",
    )
    .unwrap();
    let allowed_caps = run_trout(
        &[
            "check",
            "--manifest",
            app_caps.join("trout.toml").to_str().unwrap(),
        ],
        &cache,
    );
    assert!(
        allowed_caps.status.success(),
        "expected granted capabilities to pass: {}",
        String::from_utf8_lossy(&allowed_caps.stderr)
    );

    // --- Security Test (2): transitive trusted extern "C" and @unverified fail without root [trust] ---
    let trans_ffi = base.join("trans_ffi");
    let trans_unv = base.join("trans_unv");
    let mid_wrap = base.join("mid_wrap");
    let app_trust = base.join("app_trust");
    write_pkg(
        &trans_ffi,
        "[package]\nname = \"trans_ffi\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n",
        "lib.tr",
        "trusted extern \"C\" {\n    fn native_hook(x: i64) -> i64 ! FFI\n}\npub fn hook(x: i64) -> i64 ! FFI { native_hook(x) }\n",
    );
    write_pkg(
        &trans_unv,
        "[package]\nname = \"trans_unv\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n",
        "lib.tr",
        "@unverified\npub fn unsafe_fast(x: i64) -> i64 { x }\n",
    );
    write_pkg(
        &mid_wrap,
        "[package]\nname = \"mid_wrap\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n\n\
         [dependencies]\ntrans_ffi = { path = \"../trans_ffi\" }\ntrans_unv = { path = \"../trans_unv\" }\n",
        "lib.tr",
        "use trans_ffi\nuse trans_unv\npub fn run(x: i64) -> i64 ! FFI { trans_ffi::hook(trans_unv::unsafe_fast(x)) }\n",
    );
    write_pkg(
        &app_trust,
        "[package]\nname = \"app_trust\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n\n\
         [dependencies]\nmid_wrap = { path = \"../mid_wrap\", allow_effects = [\"FFI\"] }\n\n\
         [capabilities]\ntrans_ffi = [\"FFI\"]\n",
        "main.tr",
        "use mid_wrap\npub fn main() -> i64 ! FFI { mid_wrap::run(1) }\n",
    );

    let denied_trust = run_trout(
        &[
            "check",
            "--strict",
            "--json",
            "--manifest",
            app_trust.join("trout.toml").to_str().unwrap(),
        ],
        &cache,
    );
    assert!(!denied_trust.status.success());
    let trust_diag = String::from_utf8(denied_trust.stdout).unwrap();
    assert!(
        trust_diag.contains("L0102") && trust_diag.contains("trans_ffi"),
        "{trust_diag}"
    );
    assert!(trust_diag.contains("trans_unv"), "{trust_diag}");

    // `trout query trust-audit` surfaces both transitive entries!
    let audit = run_trout(
        &[
            "query",
            "trust-audit",
            "--json",
            "--manifest",
            app_trust.join("trout.toml").to_str().unwrap(),
        ],
        &cache,
    );
    assert!(audit.status.success());
    let audit_json = String::from_utf8(audit.stdout).unwrap();
    assert!(
        audit_json.contains("trans_ffi") && audit_json.contains("trusted_ffi"),
        "{audit_json}"
    );
    assert!(
        audit_json.contains("trans_unv") && audit_json.contains("unverified"),
        "{audit_json}"
    );

    // Approve in root `[trust]` -> passes strict check & locks into `trout.lock.spec`!
    fs::write(
        app_trust.join("trout.toml"),
        "[package]\nname = \"app_trust\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n\n\
         [dependencies]\nmid_wrap = { path = \"../mid_wrap\", allow_effects = [\"FFI\"] }\n\n\
         [capabilities]\ntrans_ffi = [\"FFI\"]\n\n\
         [trust]\npackages = [\"trans_ffi\"]\nunverified = [\"trans_unv\"]\n",
    )
    .unwrap();
    let ok_trust = run_trout(
        &[
            "check",
            "--strict",
            "--manifest",
            app_trust.join("trout.toml").to_str().unwrap(),
        ],
        &cache,
    );
    assert!(
        ok_trust.status.success(),
        "approved root [trust] should pass: {}",
        String::from_utf8_lossy(&ok_trust.stderr)
    );
    let spec_lock_path = app_trust.join("trout.lock.spec");
    let sl = run_trout(
        &[
            "spec",
            "lock",
            "--manifest",
            app_trust.join("trout.toml").to_str().unwrap(),
            "-o",
            spec_lock_path.to_str().unwrap(),
        ],
        &cache,
    );
    assert!(sl.status.success());
    let sl_text = fs::read_to_string(&spec_lock_path).unwrap();
    assert!(
        sl_text.contains("pkg:trans_ffi") && sl_text.contains("unverified:trans_unv"),
        "{sl_text}"
    );

    // --- Security Test (3): tampered dependency source AND tampered bundled Alethe certificate rejected ---
    let cert_dep = base.join("cert_dep");
    let app_cert = base.join("app_cert");
    let cert_dep_src = "pub fn safe_inc(x: i64) -> i64\n  req x >= 0 && x <= 1000\n  ens ret == x + 1 && ret > x\n{\n    x + 1\n}\n";
    write_pkg(
        &cert_dep,
        "[package]\nname = \"cert_dep\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n",
        "lib.tr",
        cert_dep_src,
    );
    write_pkg(
        &app_cert,
        "[package]\nname = \"app_cert\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n\n\
         [dependencies]\ncert_dep = { path = \"../cert_dep\" }\n",
        "main.tr",
        "use cert_dep\npub fn main() -> i64 { cert_dep::safe_inc(41) }\n",
    );

    // `--emit-proofs` exports Tier 1 certificates only. `safe_inc` is proven by Tier 0, so a
    // cold run finds nothing to export and writes nothing.
    let emit = run_trout(
        &[
            "verify",
            "--emit-proofs",
            cert_dep.join("proofs").to_str().unwrap(),
            "--manifest",
            cert_dep.join("trout.toml").to_str().unwrap(),
        ],
        &cache,
    );
    assert!(
        emit.status.success(),
        "verify --emit-proofs failed: {}",
        String::from_utf8_lossy(&emit.stderr)
    );
    assert!(
        String::from_utf8_lossy(&emit.stderr).contains("no Tier 1 certificates to export"),
        "{}",
        String::from_utf8_lossy(&emit.stderr)
    );
    assert!(!cert_dep.join("proofs").exists());

    // Fetch lockfile and verify the dependency locally -> PASSES.
    assert!(
        run_trout(
            &[
                "fetch",
                "--manifest",
                app_cert.join("trout.toml").to_str().unwrap(),
            ],
            &cache,
        )
        .status
        .success()
    );
    let verify_locked = run_trout(
        &[
            "verify",
            "--locked",
            "--json",
            "--manifest",
            app_cert.join("trout.toml").to_str().unwrap(),
        ],
        &cache,
    );
    assert!(
        verify_locked.status.success(),
        "locked verify failed: {}\n{}",
        String::from_utf8_lossy(&verify_locked.stderr),
        String::from_utf8_lossy(&verify_locked.stdout)
    );
    let vl_json = String::from_utf8(verify_locked.stdout).unwrap();
    assert!(vl_json.contains("\"verified\": true"), "{vl_json}");

    // Tamper A: modify dependency source file -> rejected with L0201!
    fs::write(
        cert_dep.join("src/lib.tr"),
        "pub fn safe_inc(x: i64) -> i64\n  req x >= 0 && x <= 1000\n  ens ret == x + 1 && ret > x\n{\n    x + 2\n}\n",
    )
    .unwrap();
    let tampered_src = run_trout(
        &[
            "verify",
            "--manifest",
            app_cert.join("trout.toml").to_str().unwrap(),
        ],
        &cache,
    );
    assert!(!tampered_src.status.success());
    assert!(
        String::from_utf8_lossy(&tampered_src.stderr).contains("L0201"),
        "{}",
        String::from_utf8_lossy(&tampered_src.stderr)
    );
    fs::write(cert_dep.join("src/lib.tr"), cert_dep_src).unwrap();

    // Tamper B and C: a dependency ships bundle v2 files under the true key of its own
    // escalating VC (`gap` is satisfiable over the reals, so it reaches Tier 1). A `:rule
    // hole` certificate, then one with corrupt Farkas weights, are rejected by trout-kernel
    // with `V0106` and never prove the obligation.
    let hole_dep = base.join("hole_dep");
    let app_hole = base.join("app_hole");
    write_pkg(
        &hole_dep,
        "[package]\nname = \"hole_dep\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n",
        "lib.tr",
        "pub fn gap(x: i64, y: i64) -> i64\n  req x + y == 1 && x - y == 0\n  ens ret == 7\n{\n    5\n}\n",
    );
    write_pkg(
        &app_hole,
        "[package]\nname = \"app_hole\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n\n\
         [dependencies]\nhole_dep = { path = \"../hole_dep\" }\n",
        "main.tr",
        "use hole_dep\npub fn main() -> i64 { 0 }\n",
    );
    let app_hole_manifest = app_hole.join("trout.toml");
    let (key, asserts) = escalated_vc(&base, &app_hole_manifest, &cache);
    let cert_file = hole_dep.join("proofs").join(format!("{key}.alethe"));
    let header = format!(
        "; trout-proof-bundle-v2\n; vc_sha256: {key}\n; package: hole_dep\n; symbol: gap\n"
    );
    fs::create_dir_all(hole_dep.join("proofs")).unwrap();
    let atoms: Vec<&String> = asserts.iter().filter(|a| !a.starts_with("(not ")).collect();
    let tampered = [
        format!(
            "{header}(assume h0 {})\n(step t0 (cl) :rule hole :premises (h0))\n",
            asserts[0]
        ),
        format!(
            "{header}(assume h1 {})\n(assume h2 {})\n(step t1 (cl) :rule la_generic :premises (h1 h2) :args (1 1))\n",
            atoms[0], atoms[1]
        ),
    ];
    for (cert, rejection) in tampered.iter().zip(["hole", "la_generic"]) {
        fs::write(&cert_file, cert).unwrap();
        let out = run_trout(
            &[
                "verify",
                "--json",
                "--manifest",
                app_hole_manifest.to_str().unwrap(),
            ],
            &cache,
        );
        assert!(!out.status.success());
        let json = String::from_utf8(out.stdout).unwrap();
        assert!(json.contains("\"verified\": false"), "{json}");
        assert_eq!(
            report_status(&json, "pkg__hole_dep__gap"),
            "unknown",
            "{json}"
        );
        assert!(
            json.contains("\"code\": \"V0106\"")
                && json.contains(&cert_file.canonicalize().unwrap().display().to_string())
                && json.contains(rejection),
            "{json}"
        );
    }

    // Local verification of `app_cert` is answered from the global cache (`TROUT_CACHE_DIR`)
    // on a warm run.
    let fallback_cold = run_trout(
        &[
            "verify",
            "--json",
            "--manifest",
            app_cert.join("trout.toml").to_str().unwrap(),
        ],
        &cache,
    );
    assert!(
        fallback_cold.status.success(),
        "fallback verify failed: {}",
        String::from_utf8_lossy(&fallback_cold.stderr)
    );
    let fallback_warm = run_trout(
        &[
            "verify",
            "--json",
            "--manifest",
            app_cert.join("trout.toml").to_str().unwrap(),
        ],
        &cache,
    );
    assert!(fallback_warm.status.success());
    let warm_json = String::from_utf8(fallback_warm.stdout).unwrap();
    assert!(warm_json.contains("\"verified\": true"));
    assert!(
        !warm_json.contains("\"disk_proof_hits\": 0"),
        "expected warm global cache hit after fallback, got: {warm_json}"
    );

    let _ = fs::remove_dir_all(&base);
}
