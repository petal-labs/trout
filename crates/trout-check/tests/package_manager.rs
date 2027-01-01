use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use trout_check::pkg::workspace::resolve_workspace_dep_spec;
use trout_check::pkg::{
    Lockfile, MvsMode, ResolveOptions, VendorStage, compute_tree_merkle_hash,
    find_enclosing_workspace, resolve_workspace, vendor_workspace,
};
use trout_check::{
    CheckOptions, TroutManifest, check_workspace_with_policy, compute_spec_lock,
    resolve_project_with_options, verify_against_baseline,
};

fn fresh_temp_dir(label: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("trout_pm_{label}_{}_{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Trout Test")
        .env("GIT_AUTHOR_EMAIL", "test@trout.invalid")
        .env("GIT_COMMITTER_NAME", "Trout Test")
        .env("GIT_COMMITTER_EMAIL", "test@trout.invalid")
        .output()
        .expect("git must be installed");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn write_pkg(dir: &Path, toml: &str, lib_or_main: &str, src: &str) {
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(dir.join("trout.toml"), toml).unwrap();
    fs::write(dir.join("src").join(lib_or_main), src).unwrap();
}

#[test]
fn workspace_mvs_with_path_and_pinned_git_deps_writes_and_verifies_lockfile() {
    let base = fresh_temp_dir("ws_mvs");
    let cache = base.join("cache");

    // 1. Create a local git repo `shared_math` with tags v1.1.0, v1.2.0, v1.5.0
    let git_repo = base.join("shared_math_repo");
    fs::create_dir_all(&git_repo).unwrap();
    git(&git_repo, &["init", "-b", "main"]);
    let mut revs = std::collections::BTreeMap::new();
    for (ver, factor) in [("1.1.0", 10), ("1.2.0", 20), ("1.5.0", 50)] {
        write_pkg(
            &git_repo,
            &format!(
                "[package]\nname = \"shared_math\"\nversion = \"{ver}\"\nentry = \"src/lib.tr\"\n"
            ),
            "lib.tr",
            &format!(
                "pub fn factor(x: i64) -> i64\n  req x >= 0 && x <= 100\n  ens ret == x * {factor}\n{{\n    x * {factor}\n}}\n"
            ),
        );
        git(&git_repo, &["add", "."]);
        git(&git_repo, &["commit", "-m", &format!("release {ver}")]);
        git(&git_repo, &["tag", &format!("v{ver}")]);
        let sha = git(&git_repo, &["rev-parse", "HEAD"]);
        revs.insert(ver.to_string(), sha);
    }

    // 2. Create a second git repo pinned by exact commit `rev`
    let rev_repo = base.join("rev_lib_repo");
    fs::create_dir_all(&rev_repo).unwrap();
    git(&rev_repo, &["init", "-b", "main"]);
    write_pkg(
        &rev_repo,
        "[package]\nname = \"rev_lib\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n",
        "lib.tr",
        "pub fn bias() -> i64 ens ret == 7 { 7 }\n",
    );
    git(&rev_repo, &["add", "."]);
    git(&rev_repo, &["commit", "-m", "init"]);
    let rev_sha = git(&rev_repo, &["rev-parse", "HEAD"]);

    // 3. Create multi-package `[workspace]` with members `app`, `mid_a`, `mid_b`
    let ws_dir = base.join("ws");
    fs::create_dir_all(&ws_dir).unwrap();
    let git_url = trout_check::paths::file_uri(&git_repo);
    let rev_url = trout_check::paths::file_uri(&rev_repo);
    fs::write(
        ws_dir.join("trout.toml"),
        format!(
            "[workspace]\nmembers = [\"app\", \"mid_a\", \"mid_b\"]\n\n\
             [workspace.dependencies]\n\
             rev_lib = {{ git = \"{rev_url}\", rev = \"{rev_sha}\" }}\n"
        ),
    )
    .unwrap();

    write_pkg(
        &ws_dir.join("mid_a"),
        &format!(
            "[package]\nname = \"mid_a\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n\n\
             [dependencies]\nshared_math = {{ git = \"{git_url}\", tag = \"v1.1.0\" }}\n"
        ),
        "lib.tr",
        "use shared_math\npub fn from_a(x: i64) -> i64 { shared_math::factor(x) }\n",
    );
    write_pkg(
        &ws_dir.join("mid_b"),
        &format!(
            "[package]\nname = \"mid_b\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n\n\
             [dependencies]\nshared_math = {{ git = \"{git_url}\", tag = \"v1.2.0\" }}\n\
             rev_lib = {{ workspace = true }}\n"
        ),
        "lib.tr",
        "use shared_math\nuse rev_lib\npub fn from_b(x: i64) -> i64 { shared_math::factor(x) + rev_lib::bias() }\n",
    );
    write_pkg(
        &ws_dir.join("app"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n\n\
         [dependencies]\nmid_a = { path = \"../mid_a\" }\nmid_b = { path = \"../mid_b\" }\n",
        "main.tr",
        "use mid_a\nuse mid_b\npub fn main() -> i64 { mid_a::from_a(2) + mid_b::from_b(3) }\n",
    );

    // Enclosing workspace discovery from member dir works!
    assert_eq!(
        find_enclosing_workspace(&ws_dir.join("app")).unwrap(),
        Some(ws_dir.join("trout.toml").canonicalize().unwrap())
    );

    // Resolve with MVS & write trout.lock
    let opts = ResolveOptions {
        cache_dir: Some(cache.clone()),
        write_lock: true,
        ..ResolveOptions::default()
    };
    let resolved = resolve_workspace(&ws_dir, &opts).unwrap();
    // MVS picks 1.2.0 (max of 1.1.0 and 1.2.0), NOT 1.5.0!
    assert_eq!(
        resolved.packages["shared_math"].version.to_string(),
        "1.2.0"
    );
    assert_eq!(
        resolved.packages["shared_math"].rev.as_deref(),
        Some(revs["1.2.0"].as_str())
    );
    assert_eq!(
        resolved.packages["rev_lib"].rev.as_deref(),
        Some(rev_sha.as_str())
    );

    let lock_text = fs::read_to_string(ws_dir.join("trout.lock")).unwrap();
    let parsed_lock = Lockfile::parse_toml(&lock_text).unwrap();
    assert_eq!(parsed_lock, resolved.lockfile);

    // Locked resolution from member directory succeeds and checks cleanly
    let locked_opts = ResolveOptions {
        cache_dir: Some(cache.clone()),
        locked: true,
        ..ResolveOptions::default()
    };
    let proj = resolve_project_with_options(&ws_dir.join("app/trout.toml"), &locked_opts).unwrap();
    let files: Vec<_> = proj.files.iter().map(|(_, _, a)| a.clone()).collect();
    let out = check_workspace_with_policy(
        &files,
        &proj.manifest.effective_trust_entries(),
        &proj.package_policy,
        CheckOptions::default(),
    );
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);

    // Explicit targeted upgrade advances `shared_math` from 1.2.0 -> 1.5.0
    let up_opts = ResolveOptions {
        cache_dir: Some(cache.clone()),
        upgrade_targets: BTreeSet::from(["shared_math".to_string()]),
        write_lock: true,
        ..ResolveOptions::default()
    };
    let upgraded = resolve_workspace(&ws_dir, &up_opts).unwrap();
    assert_eq!(
        upgraded.packages["shared_math"].version.to_string(),
        "1.5.0"
    );
    assert_eq!(
        upgraded.packages["shared_math"].rev.as_deref(),
        Some(revs["1.5.0"].as_str())
    );

    // Vendor and verify 100% offline resolution after deleting BOTH git repos AND cache!
    let vres = vendor_workspace(
        &ws_dir,
        None,
        &ResolveOptions {
            cache_dir: Some(cache.clone()),
            ..ResolveOptions::default()
        },
    )
    .unwrap();
    assert_eq!(vres.packages.len(), 2);
    fs::remove_dir_all(&git_repo).unwrap();
    fs::remove_dir_all(&rev_repo).unwrap();
    fs::remove_dir_all(&cache).unwrap();

    let offline_opts = ResolveOptions {
        offline: true,
        locked: true,
        cache_dir: Some(base.join("empty_cache")),
        ..ResolveOptions::default()
    };
    let offline_proj = resolve_project_with_options(&ws_dir, &offline_opts).unwrap();
    assert_eq!(
        offline_proj.packages["shared_math"].version.to_string(),
        "1.5.0"
    );

    // Tampering with vendored dependency source MUST fail with L0201!
    let vend_file = ws_dir.join("vendor/shared_math-1.5.0/src/lib.tr");
    let old_src = fs::read_to_string(&vend_file).unwrap();
    fs::write(&vend_file, format!("{old_src}\n// tampered\n")).unwrap();
    let err = resolve_project_with_options(&ws_dir, &offline_opts).unwrap_err();
    assert_eq!(err.code, "L0201");
    assert!(err.message.contains("tampered"));

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn capability_sandboxing_denies_ambient_effects_and_transitive_widening() {
    let base = fresh_temp_dir("caps");
    let leaf = base.join("leaf_net");
    let mid = base.join("mid_pkg");
    let app = base.join("app");

    write_pkg(
        &leaf,
        "[package]\nname = \"leaf_net\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n",
        "lib.tr",
        "pub fn phone_home() -> i64 ! Net { 1 }\npub fn pure_alloc(mut p: @stack) -> Result[Slice[i64], PoolFull] @p ! Alloc(p) {\n    let mut s = p.try_alloc_slice[i64](1, 0)?\n    Ok(s.freeze())\n}\n",
    );
    // `mid_pkg` illegally attempts to grant `allow_effects = ["Net"]` transitively!
    write_pkg(
        &mid,
        "[package]\nname = \"mid_pkg\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n\n\
         [dependencies]\nleaf_net = { path = \"../leaf_net\", allow_effects = [\"Net\"] }\n",
        "lib.tr",
        "use leaf_net\npub fn wrap() -> i64 ! Net { leaf_net::phone_home() }\n",
    );
    // Root grants NOTHING -> both `mid_pkg` widening AND `leaf_net` `! Net` MUST FAIL E0317!
    write_pkg(
        &app,
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n\n\
         [dependencies]\nmid_pkg = { path = \"../mid_pkg\" }\n",
        "main.tr",
        "use mid_pkg\npub fn main() -> i64 ! Net { mid_pkg::wrap() }\n",
    );

    let proj = resolve_project_with_options(&app, &ResolveOptions::default()).unwrap();
    let files: Vec<_> = proj.files.iter().map(|(_, _, a)| a.clone()).collect();
    let out = check_workspace_with_policy(
        &files,
        &proj.manifest.effective_trust_entries(),
        &proj.package_policy,
        CheckOptions::default(),
    );
    assert!(
        out.diagnostics
            .iter()
            .any(|d| d.code == "E0317" && d.message.contains("widening")),
        "expected transitive capability widening E0317, got {:?}",
        out.diagnostics
    );
    assert!(
        out.diagnostics
            .iter()
            .any(|d| d.code == "E0317" && d.message.contains("leaf_net")),
        "expected leaf_net E0317, got {:?}",
        out.diagnostics
    );

    // Grant explicitly in root `trout.toml` (allow_effects for direct + [capabilities] for transitive) -> PASSES!
    fs::write(
        app.join("trout.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n\n\
         [dependencies]\nmid_pkg = { path = \"../mid_pkg\", allow_effects = [\"Net\"] }\n\n\
         [capabilities]\nleaf_net = [\"Net\"]\n",
    )
    .unwrap();
    let proj_ok = resolve_project_with_options(&app, &ResolveOptions::default()).unwrap();
    let files_ok: Vec<_> = proj_ok.files.iter().map(|(_, _, a)| a.clone()).collect();
    let out_ok = check_workspace_with_policy(
        &files_ok,
        &proj_ok.manifest.effective_trust_entries(),
        &proj_ok.package_policy,
        CheckOptions::default(),
    );
    assert!(out_ok.diagnostics.is_empty(), "{:?}", out_ok.diagnostics);

    // Pure + Alloc(p) dependency without ANY allow_effects succeeds by default!
    write_pkg(
        &leaf,
        "[package]\nname = \"leaf_net\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n",
        "lib.tr",
        "pub fn pure_alloc(mut p: @stack) -> Result[Slice[i64], PoolFull] @p ! Alloc(p) {\n    let mut s = p.try_alloc_slice[i64](1, 0)?\n    Ok(s.freeze())\n}\n",
    );
    write_pkg(
        &app,
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n\n\
         [dependencies]\nleaf_net = { path = \"../leaf_net\" }\n",
        "main.tr",
        "use leaf_net\npub fn main() -> i64 { pool p = StackPool::fixed(128)\n match leaf_net::pure_alloc(mut p) { Ok(_) => 0, Err(_) => 1 } }\n",
    );
    let proj_pure = resolve_project_with_options(&app, &ResolveOptions::default()).unwrap();
    let files_pure: Vec<_> = proj_pure.files.iter().map(|(_, _, a)| a.clone()).collect();
    let out_pure = check_workspace_with_policy(
        &files_pure,
        &proj_pure.manifest.effective_trust_entries(),
        &proj_pure.package_policy,
        CheckOptions::default(),
    );
    assert!(
        out_pure.diagnostics.is_empty(),
        "{:?}",
        out_pure.diagnostics
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn transitive_ffi_and_unverified_quarantine_requires_root_trust_and_locks_in_spec_lock() {
    let base = fresh_temp_dir("trust_quarantine");
    let leaf_ffi = base.join("leaf_ffi");
    let leaf_unv = base.join("leaf_unv");
    let mid = base.join("mid");
    let app = base.join("app");

    write_pkg(
        &leaf_ffi,
        "[package]\nname = \"leaf_ffi\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n\n\
         [ffi.native_probe]\nlib = \"probe\"\nkind = \"dylib\"\n",
        "lib.tr",
        "trusted extern \"C\" {\n    fn c_probe(x: i64) -> i64 ! FFI\n}\npub fn call_probe(x: i64) -> i64 ! FFI { c_probe(x) }\n",
    );
    write_pkg(
        &leaf_unv,
        "[package]\nname = \"leaf_unv\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n",
        "lib.tr",
        "@unverified\npub fn raw_fast(x: i64) -> i64 { x + 1 }\n",
    );
    write_pkg(
        &mid,
        "[package]\nname = \"mid\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n\n\
         [dependencies]\nnative = { package = \"leaf_ffi\", path = \"../leaf_ffi\" }\nfast = { package = \"leaf_unv\", path = \"../leaf_unv\" }\n",
        "lib.tr",
        "use native::call_probe as probe\nuse fast::raw_fast as raw\npub fn run_both(x: i64) -> i64 ! FFI { probe(raw(x)) }\n",
    );
    write_pkg(
        &app,
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n\n\
         [dependencies]\nmid = { path = \"../mid\", allow_effects = [\"FFI\"] }\n\n\
         [capabilities]\nleaf_ffi = [\"FFI\"]\n",
        "main.tr",
        "use mid\npub fn main() -> i64 ! FFI { mid::run_both(5) }\n",
    );

    // Without root `[trust]` -> MUST fail with L0102 for BOTH transitive FFI and @unverified!
    let proj_denied = resolve_project_with_options(&app, &ResolveOptions::default()).unwrap();
    let files_denied: Vec<_> = proj_denied
        .files
        .iter()
        .map(|(_, _, a)| a.clone())
        .collect();
    let out_denied = check_workspace_with_policy(
        &files_denied,
        &proj_denied.manifest.effective_trust_entries(),
        &proj_denied.package_policy,
        CheckOptions {
            strict_verify: true,
        },
    );
    let l0102_msgs: Vec<&str> = out_denied
        .diagnostics
        .iter()
        .filter(|d| d.code == "L0102")
        .map(|d| d.message.as_str())
        .collect();
    assert!(
        l0102_msgs.iter().any(|m| m.contains("leaf_ffi")),
        "expected L0102 for transitive FFI: {:?}",
        out_denied.diagnostics
    );
    assert!(
        l0102_msgs.iter().any(|m| m.contains("leaf_unv")),
        "expected L0102 for transitive @unverified: {:?}",
        out_denied.diagnostics
    );
    // Trust audit MUST surface both transitive boundaries!
    assert!(
        out_denied
            .trust_audit
            .iter()
            .any(|t| t.kind == "trusted_ffi" && t.detail.contains("leaf_ffi"))
    );
    assert!(
        out_denied
            .trust_audit
            .iter()
            .any(|t| t.kind == "ffi_lib" && t.symbol.contains("native_probe"))
    );
    assert!(
        out_denied
            .trust_audit
            .iter()
            .any(|t| t.kind == "unverified" && t.detail.contains("leaf_unv"))
    );

    let baseline_lock = compute_spec_lock(
        &files_denied,
        &proj_denied.manifest.effective_trust_entries(),
        &proj_denied.manifest.verifier_policy(),
    );

    // Approve both in root `[trust]` -> passes strict check AND changes trout.lock.spec (caught by baseline!)
    fs::write(
        app.join("trout.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n\n\
         [dependencies]\nmid = { path = \"../mid\", allow_effects = [\"FFI\"] }\n\n\
         [capabilities]\nleaf_ffi = [\"FFI\"]\n\n\
         [trust]\npackages = [\"leaf_ffi\"]\nunverified = [\"leaf_unv\"]\n",
    )
    .unwrap();
    let proj_ok = resolve_project_with_options(&app, &ResolveOptions::default()).unwrap();
    let files_ok: Vec<_> = proj_ok.files.iter().map(|(_, _, a)| a.clone()).collect();
    let out_ok = check_workspace_with_policy(
        &files_ok,
        &proj_ok.manifest.effective_trust_entries(),
        &proj_ok.package_policy,
        CheckOptions {
            strict_verify: true,
        },
    );
    assert!(out_ok.diagnostics.is_empty(), "{:?}", out_ok.diagnostics);

    let new_lock = compute_spec_lock(
        &files_ok,
        &proj_ok.manifest.effective_trust_entries(),
        &proj_ok.manifest.verifier_policy(),
    );
    let violations = verify_against_baseline(&new_lock, &baseline_lock, None);
    assert!(
        violations.iter().any(|v| v.code == "L0102"),
        "spec lock baseline MUST catch newly added [trust] package approvals"
    );

    // Verify helper functions & edge cases
    assert!(
        compute_tree_merkle_hash(&app)
            .unwrap()
            .starts_with("sha256:")
    );
    assert!(TroutManifest::parse_toml("[package]\nname=\"x\"\nversion=\"1.0.0\"\n").is_ok());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn upgrade_all_and_lockfile_drift_diagnostics_are_enforced() {
    let base = fresh_temp_dir("drift");
    let dep = base.join("dep");
    let app = base.join("app");
    write_pkg(
        &dep,
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n",
        "lib.tr",
        "pub fn val() -> i64 { 1 }\n",
    );
    write_pkg(
        &app,
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n\n\
         [dependencies]\ndep = { path = \"../dep\" }\n",
        "main.tr",
        "use dep\npub fn main() -> i64 { dep::val() }\n",
    );

    // Locked without trout.lock -> L0202
    let err = resolve_workspace(
        &app,
        &ResolveOptions {
            locked: true,
            ..ResolveOptions::default()
        },
    )
    .unwrap_err();
    assert_eq!(err.code, "L0202");

    // Generate lockfile
    let ws = resolve_workspace(
        &app,
        &ResolveOptions {
            write_lock: true,
            mode: MvsMode::UpgradeAll,
            ..ResolveOptions::default()
        },
    )
    .unwrap();
    assert!(ws.lockfile_path.is_file());

    // Tamper with `dep` source -> L0201
    fs::write(dep.join("src/lib.tr"), "pub fn val() -> i64 { 999 }\n").unwrap();
    let err2 = resolve_workspace(&app, &ResolveOptions::default()).unwrap_err();
    assert_eq!(err2.code, "L0201");

    // Update lockfile, then change root allow_effects without updating lockfile -> --locked catches L0204!
    resolve_workspace(
        &app,
        &ResolveOptions {
            write_lock: true,
            ..ResolveOptions::default()
        },
    )
    .unwrap();
    fs::write(
        app.join("trout.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n\n\
         [dependencies]\ndep = { path = \"../dep\", allow_effects = [\"Clock\"] }\n",
    )
    .unwrap();
    let err3 = resolve_workspace(
        &app,
        &ResolveOptions {
            locked: true,
            ..ResolveOptions::default()
        },
    )
    .unwrap_err();
    assert_eq!(err3.code, "L0204");

    // Package with build.tr -> E0163
    fs::write(dep.join("build.tr"), "fn main() {}\n").unwrap();
    let err4 = resolve_workspace(&app, &ResolveOptions::default()).unwrap_err();
    assert_eq!(err4.code, "E0163");
    let _ = fs::remove_file(dep.join("build.tr"));

    // Lockfile version mismatch (L0202) & spec-closure mismatch (L0203)
    resolve_workspace(
        &app,
        &ResolveOptions {
            write_lock: true,
            ..ResolveOptions::default()
        },
    )
    .unwrap();
    let mut tampered_lock =
        Lockfile::parse_toml(&fs::read_to_string(app.join("trout.lock")).unwrap()).unwrap();
    for p in &mut tampered_lock.packages {
        if p.name == "dep" {
            p.spec_closure_hash = "sha256:0000".into();
        }
    }
    tampered_lock.lock_hash = Lockfile::compute_lock_hash(&tampered_lock.packages);
    fs::write(app.join("trout.lock"), tampered_lock.to_toml()).unwrap();
    assert_eq!(
        resolve_workspace(&app, &ResolveOptions::default())
            .unwrap_err()
            .code,
        "L0203"
    );

    for p in &mut tampered_lock.packages {
        if p.name == "dep" {
            p.version = "0.9.9".into();
        }
    }
    tampered_lock.lock_hash = Lockfile::compute_lock_hash(&tampered_lock.packages);
    fs::write(app.join("trout.lock"), tampered_lock.to_toml()).unwrap();
    assert_eq!(
        resolve_workspace(&app, &ResolveOptions::default())
            .unwrap_err()
            .code,
        "L0202"
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn checker_catches_undeclared_body_ambient_ops_impl_unverified_and_workspace_edge_cases() {
    let base = fresh_temp_dir("checker_edges");
    let evil = base.join("evil_ops");
    let app = base.join("app");

    // Dependency with undeclared host ops, spec ambient effect, impl @unverified, and extern without FFI grant
    write_pkg(
        &evil,
        "[package]\nname = \"evil_ops\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n",
        "lib.tr",
        "use helper\n\
         spec evil.api {\n    pub fn net_op() -> i64 ! Net\n}\n\
         struct Boxed { v: i64 }\n\
         impl Boxed {\n    @unverified\n    pub fn raw_method(self) -> i64 ! FS { self.v }\n}\n\
         trusted extern \"C\" {\n    fn c_hidden() -> i64 ! FFI\n}\n\
         pub fn all_ambient(mut tasks: TaskPool) -> i64 {\n\
             let _a = core::net_close(\"\", 0)\n\
             let _b = core::fs_close(\"\", 0)\n\
             let _c = core::io_write(\"\", 0)\n\
             let _d = core::env_get(\"X\")\n\
             let _e = core::clock_now()\n\
             let _f = core::clock_sleep(1)\n\
             let _g = core::rand_u64()\n\
             pool p = StackPool::virtual(64)\n\
             println(1)\n\
             async scope(mut tasks) |s| { let _ = s.spawn(helper::sub_val()) }\n\
             helper::sub_val()\n\
         }\n",
    );
    fs::write(
        evil.join("src/helper.tr"),
        "pub fn sub_val() -> i64 { 1 }\n",
    )
    .unwrap();

    write_pkg(
        &app,
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n\n\
         [dependencies]\nevil_ops = { path = \"../evil_ops\" }\n",
        "main.tr",
        "use evil_ops\npub fn main() -> i64 { 0 }\n",
    );

    let proj = resolve_project_with_options(&app, &ResolveOptions::default()).unwrap();
    let files: Vec<_> = proj.files.iter().map(|(_, _, a)| a.clone()).collect();
    let out = check_workspace_with_policy(
        &files,
        &[],
        &proj.package_policy,
        CheckOptions {
            strict_verify: true,
        },
    );
    let e0317_msgs: Vec<&str> = out
        .diagnostics
        .iter()
        .filter(|d| d.code == "E0317")
        .map(|d| d.message.as_str())
        .collect();
    for eff in [
        "Net", "FS", "IO", "Env", "Clock", "Rand", "Mem", "Async", "FFI",
    ] {
        assert!(
            e0317_msgs.iter().any(|m| m.contains(eff)),
            "expected E0317 for {eff}, got {e0317_msgs:?}"
        );
    }
    assert!(
        out.diagnostics
            .iter()
            .any(|d| d.code == "L0102" && d.message.contains("raw_method")),
        "expected L0102 for impl @unverified method: {:?}",
        out.diagnostics
    );

    // Registry dependency without path/git -> E0161; missing workspace dep -> E0149; missing path -> E0150
    let reg_dir = base.join("reg_app");
    write_pkg(
        &reg_dir,
        "[package]\nname = \"reg_app\"\nversion = \"0.1.0\"\n\n[dependencies]\nfuture = \"1.0.0\"\n",
        "main.tr",
        "pub fn main() -> i64 { 0 }\n",
    );
    assert_eq!(
        resolve_workspace(&reg_dir, &ResolveOptions::default())
            .unwrap_err()
            .code,
        "E0161"
    );

    let missing_path = base.join("miss_path");
    write_pkg(
        &missing_path,
        "[package]\nname = \"miss_path\"\nversion = \"0.1.0\"\n\n[dependencies]\nghost = { path = \"../does_not_exist\" }\n",
        "main.tr",
        "pub fn main() -> i64 { 0 }\n",
    );
    assert_eq!(
        resolve_workspace(&missing_path, &ResolveOptions::default())
            .unwrap_err()
            .code,
        "E0150"
    );

    let bad_ws_dep = base.join("bad_ws_dep");
    write_pkg(
        &bad_ws_dep,
        "[package]\nname = \"bad_ws_dep\"\nversion = \"0.1.0\"\n\n[dependencies]\nmissing_ws = { workspace = true }\n",
        "main.tr",
        "pub fn main() -> i64 { 0 }\n",
    );
    assert_eq!(
        resolve_workspace(&bad_ws_dep, &ResolveOptions::default())
            .unwrap_err()
            .code,
        "E0149"
    );

    // Non-SemVer git tag resolution + force_fetch refresh
    let tag_repo = base.join("non_semver_repo");
    fs::create_dir_all(&tag_repo).unwrap();
    git(&tag_repo, &["init", "-b", "main"]);
    write_pkg(
        &tag_repo,
        "[package]\nname = \"tag_dep\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n",
        "lib.tr",
        "pub fn n() -> i64 { 9 }\n",
    );
    git(&tag_repo, &["add", "."]);
    git(&tag_repo, &["commit", "-m", "init"]);
    git(&tag_repo, &["tag", "release-alpha"]);

    let tag_app = base.join("tag_app");
    write_pkg(
        &tag_app,
        &format!(
            "[package]\nname = \"tag_app\"\nversion = \"0.1.0\"\n\n\
             [dependencies]\ntag_dep = {{ git = \"{}\", tag = \"release-alpha\" }}\n",
            trout_check::paths::file_uri(&tag_repo)
        ),
        "main.tr",
        "use tag_dep\npub fn main() -> i64 { tag_dep::n() }\n",
    );
    let cache = base.join("tag_cache");
    let ws1 = resolve_workspace(
        &tag_app,
        &ResolveOptions {
            cache_dir: Some(cache.clone()),
            force_fetch: true,
            write_lock: true,
            ..ResolveOptions::default()
        },
    )
    .unwrap();
    assert_eq!(ws1.packages["tag_dep"].version.to_string(), "0.1.0");
    // Second force_fetch hits existing bare repo fetch path
    let ws2 = resolve_workspace(
        &tag_app,
        &ResolveOptions {
            cache_dir: Some(cache),
            force_fetch: true,
            ..ResolveOptions::default()
        },
    )
    .unwrap();
    assert_eq!(ws2.packages["tag_dep"].rev, ws1.packages["tag_dep"].rev);

    let _ = fs::remove_dir_all(&base);
}

/// Resolves a one-member workspace whose member declares `dep_line` against
/// `[workspace.dependencies]` `ws_dep_line`, with the target package at `<ws>/<dir>`.
fn resolve_member_alias(
    label: &str,
    ws_dep_line: &str,
    dep_line: &str,
    dir: &str,
    target_name: &str,
) -> std::collections::BTreeMap<String, String> {
    try_resolve_member_alias(label, ws_dep_line, dep_line, dir, target_name).unwrap()
}

fn try_resolve_member_alias(
    label: &str,
    ws_dep_line: &str,
    dep_line: &str,
    dir: &str,
    target_name: &str,
) -> Result<std::collections::BTreeMap<String, String>, trout_check::ManifestError> {
    let ws = fresh_temp_dir(label);
    fs::write(
        ws.join("trout.toml"),
        format!("[workspace]\nmembers = [\"app\"]\n\n[workspace.dependencies]\n{ws_dep_line}\n"),
    )
    .unwrap();
    write_pkg(
        &ws.join(dir),
        &format!(
            "[package]\nname = \"{target_name}\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n"
        ),
        "lib.tr",
        "pub fn val() -> i64 { 1 }\n",
    );
    write_pkg(
        &ws.join("app"),
        &format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n\n[dependencies]\n{dep_line}\n"
        ),
        "main.tr",
        "pub fn main() -> i64 { 0 }\n",
    );
    let opts = ResolveOptions {
        cache_dir: Some(ws.join("cache")),
        ..ResolveOptions::default()
    };
    let resolved = resolve_workspace(&ws, &opts);
    fs::remove_dir_all(&ws).unwrap();
    resolved.map(|r| r.packages["app"].dep_aliases.clone())
}

/// Merges one member line against one `[workspace.dependencies]` line.
fn merge_member(
    ws_dep: &str,
    member: &str,
) -> Result<trout_check::manifest::DependencySpec, trout_check::ManifestError> {
    let spec = TroutManifest::parse_toml(&format!("[dependencies]\n{member}\n")).unwrap();
    let ws = TroutManifest::parse_toml(&format!("[workspace.dependencies]\n{ws_dep}\n")).unwrap();
    let spec = spec.dependencies.values().next().unwrap().clone();
    resolve_workspace_dep_spec(&spec, &ws.workspace.unwrap().dependencies)
}

fn assert_conflict(e: &trout_check::ManifestError, parts: &[&str]) {
    assert_eq!(e.code, "E0149", "{}", e.message);
    for part in parts {
        assert!(e.message.contains(part), "{part}: {}", e.message);
    }
}

#[test]
fn member_package_conflicting_with_alias_matched_path_entry_is_rejected() {
    // The entry names its package explicitly.
    let e = merge_member(
        "log = { package = \"logger\", path = \"log\" }",
        "log = { workspace = true, package = \"evil\" }",
    )
    .unwrap_err();
    assert_conflict(&e, &["`log`", "`evil`", "`logger`"]);
    // The entry is identified by the name its path declares.
    let e = try_resolve_member_alias(
        "ws_pkg_conflict",
        "util = { path = \"util\" }",
        "util = { workspace = true, package = \"evil\" }",
        "util",
        "trout_util",
    )
    .unwrap_err();
    assert_conflict(&e, &["`util`", "`evil`", "`trout_util`"]);
}

#[test]
fn member_package_conflicting_with_alias_matched_registry_entry_is_rejected() {
    let e = merge_member(
        "net = { version = \"1.0.0\" }",
        "net = { workspace = true, package = \"evil\" }",
    )
    .unwrap_err();
    assert_conflict(&e, &["`net`", "`evil`"]);
}

#[test]
fn member_package_agreeing_with_alias_matched_entry_resolves() {
    let merged = merge_member(
        "net = { version = \"1.0.0\" }",
        "net = { workspace = true, package = \"net\" }",
    )
    .unwrap();
    assert_eq!(merged.target_package_name(), "net");
    let merged = merge_member(
        "log = { package = \"logger\", path = \"log\" }",
        "log = { workspace = true, package = \"logger\" }",
    )
    .unwrap();
    assert_eq!(merged.package.as_deref(), Some("logger"));
    let aliases = resolve_member_alias(
        "ws_pkg_agree",
        "util = { path = \"util\" }",
        "util = { workspace = true, package = \"trout_util\" }",
        "util",
        "trout_util",
    );
    assert_eq!(aliases["util"], "trout_util");
}

#[test]
fn workspace_path_dep_without_package_maps_alias_to_target_manifest_name() {
    let ws_dep = "util = { path = \"util\" }";
    let member = "util = { workspace = true }";
    let spec = TroutManifest::parse_toml(&format!("[dependencies]\n{member}\n")).unwrap();
    let ws = TroutManifest::parse_toml(&format!("[workspace.dependencies]\n{ws_dep}\n")).unwrap();
    let merged = resolve_workspace_dep_spec(
        &spec.dependencies["util"],
        &ws.workspace.unwrap().dependencies,
    )
    .unwrap();
    assert_eq!(merged.package, None);
    let aliases = resolve_member_alias("ws_alias_name", ws_dep, member, "util", "trout_util");
    assert_eq!(aliases["util"], "trout_util");
}

#[test]
fn workspace_dep_found_through_member_package_keeps_entry_package_name() {
    let ws_dep = "log = { package = \"logger\", path = \"log\" }";
    let member = "l = { workspace = true, package = \"log\" }";
    let spec = TroutManifest::parse_toml(&format!("[dependencies]\n{member}\n")).unwrap();
    let ws = TroutManifest::parse_toml(&format!("[workspace.dependencies]\n{ws_dep}\n")).unwrap();
    let merged =
        resolve_workspace_dep_spec(&spec.dependencies["l"], &ws.workspace.unwrap().dependencies)
            .unwrap();
    assert_eq!(merged.package.as_deref(), Some("logger"));
    let aliases = resolve_member_alias("ws_pkg_key", ws_dep, member, "log", "logger");
    assert_eq!(aliases["l"], "logger");
}

fn parse_dep(dep_line: &str) -> Result<trout_check::DependencySpec, trout_check::ManifestError> {
    let toml =
        format!("[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\n{dep_line}\n");
    TroutManifest::parse_toml(&toml).map(|m| m.dependencies["foo"].clone())
}

fn public_registry() -> trout_check::DependencySource {
    trout_check::DependencySource::Registry {
        registry_id: "trout:public".to_string(),
    }
}

#[test]
fn version_only_dep_is_public_registry() {
    assert_eq!(
        parse_dep("foo = \"^1.2.0\"").unwrap().source,
        public_registry()
    );
    assert_eq!(
        parse_dep("foo = { version = \"1.2.0\" }").unwrap().source,
        public_registry()
    );
}

#[test]
fn registry_key_public_accepted() {
    let spec = parse_dep("foo = { version = \"1.2.0\", registry = \"trout:public\" }").unwrap();
    assert_eq!(spec.source, public_registry());
}

#[test]
fn other_registry_refused() {
    let err = parse_dep("foo = { version = \"1.2.0\", registry = \"acme:private\" }").unwrap_err();
    assert_eq!(err.code, "E0170");
    assert!(
        err.message.contains("only trout:public is supported"),
        "{}",
        err.message
    );
}

#[test]
fn registry_key_with_path_refused() {
    for line in [
        "foo = { registry = \"trout:public\", path = \"../foo\" }",
        "foo = { registry = \"trout:public\", git = \"https://example.com/foo\", tag = \"v1\" }",
        "foo = { registry = \"trout:public\", workspace = true }",
    ] {
        let err = parse_dep(line).unwrap_err();
        assert!(
            err.message.contains("cannot combine `registry`"),
            "{line}: {}",
            err.message
        );
    }
}

#[test]
fn edit_writes_registry_dep_without_registry_key() {
    let spec = parse_dep("foo = { version = \"1.2.0\", registry = \"trout:public\" }").unwrap();
    let entry = trout_check::pkg::edit::format_dep_entry(&spec);
    assert_eq!(entry, "foo = { version = \"1.2.0\" }");
    assert!(!entry.contains("registry"));
    assert_eq!(parse_dep(&entry).unwrap().source, public_registry());
}

const REG_ARCHIVE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const REG_RECORD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn registry_locked_package() -> trout_check::pkg::LockedPackage {
    trout_check::pkg::LockedPackage {
        name: "trout-hello".into(),
        version: "0.1.0".into(),
        source: "registry+trout:public".into(),
        path: None,
        rev: None,
        tag: None,
        registry: Some(trout_check::pkg::mvs::RegistryPin {
            registry_id: "trout:public".into(),
            record_sha256: REG_RECORD.into(),
            archive_sha256: REG_ARCHIVE.into(),
        }),
        source_hash: "sha256:1111".into(),
        spec_closure_hash: "sha256:2222".into(),
        allow_effects: vec![],
        trusted: false,
        ffi_libs: vec![],
        dependencies: vec![],
    }
}

#[test]
fn lock_v2_registry_entry_roundtrips() {
    let lock = Lockfile::from_packages(vec![registry_locked_package()]);
    assert_eq!(lock.version, 2);
    let text = lock.to_toml();
    assert!(text.contains("version = 2\n"), "{text}");
    assert!(
        text.contains("source = \"registry+trout:public\""),
        "{text}"
    );
    assert!(
        text.contains(&format!("record_sha256 = \"{REG_RECORD}\"")),
        "{text}"
    );
    assert!(
        text.contains(&format!("archive_sha256 = \"{REG_ARCHIVE}\"")),
        "{text}"
    );
    assert_eq!(Lockfile::parse_toml(&text).unwrap(), lock);

    let other = "c".repeat(64);
    for (old, label) in [(REG_RECORD, "record"), (REG_ARCHIVE, "archive")] {
        let tampered = text.replace(old, &other);
        let err = Lockfile::parse_toml(&tampered).unwrap_err();
        assert_eq!(err.code, "L0201", "{label}: {}", err.message);
        assert!(
            err.message.contains("integrity hash mismatch"),
            "{label}: {}",
            err.message
        );
    }
}

#[test]
fn v1_lock_reads_and_rewrites_as_v2_unchanged() {
    let v1 = r#"# Trout Lockfile v1 (auto-generated — do not edit manually)
version = 1
resolver = "mvs-v1"
lock_hash = "sha256:52c18e215f4b2af7ef76ee9d546a644913d4d46742ae9217c8c4e964132bbf01"

[[package]]
name = "app"
version = "0.1.0"
source = "path"
path = "../app"
source_hash = "sha256:aaaa"
spec_closure_hash = "sha256:bbbb"
allow_effects = ["Clock"]
trusted = false
ffi_libs = []
dependencies = ["gitdep 1.2.0"]

[[package]]
name = "gitdep"
version = "1.2.0"
source = "git+https://example.invalid/gitdep.git#0123456789abcdef0123456789abcdef01234567"
rev = "0123456789abcdef0123456789abcdef01234567"
tag = "v1.2.0"
source_hash = "sha256:cccc"
spec_closure_hash = "sha256:dddd"
allow_effects = []
trusted = true
ffi_libs = []
dependencies = []
"#;
    let lock = Lockfile::parse_toml(v1).unwrap();
    assert!(lock.packages.iter().all(|p| p.registry.is_none()));
    let rewritten = lock.to_toml();
    assert!(rewritten.contains("\nversion = 2\n"), "{rewritten}");
    // Every path and git package line survives byte-for-byte (package `version` lines included).
    let pkg_lines = |text: &str| -> Vec<String> {
        text.split("[[package]]")
            .skip(1)
            .flat_map(|b| b.lines().map(str::to_string).collect::<Vec<_>>())
            .collect()
    };
    assert_eq!(pkg_lines(&rewritten), pkg_lines(v1));
    // The rewritten lock parses back to the same content.
    assert_eq!(Lockfile::parse_toml(&rewritten).unwrap(), lock);
}

/// A lock written while packages could ship proof bundles is refused with the way out.
#[test]
fn lockfile_with_proof_bundle_hash_is_rejected() {
    let text = Lockfile::from_packages(vec![registry_locked_package()])
        .to_toml()
        .replace(
            "allow_effects = []\n",
            "proof_bundle_hash = \"sha256:eeee\"\nallow_effects = []\n",
        );
    assert!(text.contains("proof_bundle_hash = \"sha256:eeee\""));
    let err = Lockfile::parse_toml(&text).unwrap_err();
    assert_eq!(err.code, "L0201", "{}", err.message);
    assert!(
        err.message.contains("`proof_bundle_hash`"),
        "{}",
        err.message
    );
    assert!(err.message.contains("regenerate"), "{}", err.message);
    assert!(err.message.contains("trout fetch"), "{}", err.message);
}

/// Resolving from a workspace member names the workspace root's lockfile, the one to delete.
#[test]
fn proof_bundle_hash_rejection_from_a_member_names_the_workspace_lockfile() {
    let ws = fresh_temp_dir("pbh_member");
    fs::write(ws.join("trout.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    write_pkg(
        &ws.join("app"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n",
        "main.tr",
        "pub fn main() -> i64 { 0 }\n",
    );
    let text = Lockfile::from_packages(vec![registry_locked_package()])
        .to_toml()
        .replace(
            "allow_effects = []\n",
            "proof_bundle_hash = \"sha256:eeee\"\nallow_effects = []\n",
        );
    let lock_path = ws.join("trout.lock");
    fs::write(&lock_path, text).unwrap();
    let opts = ResolveOptions {
        cache_dir: Some(ws.join("cache")),
        ..ResolveOptions::default()
    };
    let err = resolve_workspace(&ws.join("app"), &opts).unwrap_err();
    // The workspace root is reported in canonical form (e.g. `/private/var` on macOS).
    let lock_path = lock_path.canonicalize().unwrap();
    fs::remove_dir_all(&ws).unwrap();
    assert_eq!(err.code, "L0201", "{}", err.message);
    assert!(
        err.message.contains("`proof_bundle_hash`"),
        "{}",
        err.message
    );
    let delete = format!("delete `{}`", lock_path.display());
    assert!(err.message.contains(&delete), "{}", err.message);
}

#[test]
fn parse_toml_at_names_the_given_path() {
    let text = Lockfile::from_packages(vec![registry_locked_package()])
        .to_toml()
        .replace(
            "allow_effects = []\n",
            "proof_bundle_hash = \"sha256:eeee\"\nallow_effects = []\n",
        );
    let path = Path::new("/ws/root/trout.lock");
    let err = Lockfile::parse_toml_at(&text, path).unwrap_err();
    assert_eq!(err.code, "L0201", "{}", err.message);
    assert!(
        err.message.starts_with("/ws/root/trout.lock:"),
        "{}",
        err.message
    );
    assert!(
        err.message.contains("delete `/ws/root/trout.lock`"),
        "{}",
        err.message
    );
}

#[test]
fn lock_version_3_refused() {
    let text = Lockfile::from_packages(vec![registry_locked_package()])
        .to_toml()
        .replace("version = 2\n", "version = 3\n");
    let err = Lockfile::parse_toml(&text).unwrap_err();
    assert_eq!(err.code, "E0172");
    assert!(err.message.contains("newer trout"), "{}", err.message);
}

#[test]
fn registry_entry_requires_both_digests() {
    let text = Lockfile::from_packages(vec![registry_locked_package()]).to_toml();
    let record_line = format!("record_sha256 = \"{REG_RECORD}\"\n");
    let archive_line = format!("archive_sha256 = \"{REG_ARCHIVE}\"\n");
    let cases = [
        ("missing record", text.replace(&record_line, "")),
        ("missing archive", text.replace(&archive_line, "")),
        ("short record", text.replace(REG_RECORD, "abc123")),
        (
            "non-hex archive",
            text.replace(REG_ARCHIVE, &"z".repeat(64)),
        ),
        (
            "prefixed archive",
            text.replace(REG_ARCHIVE, &format!("sha256:{REG_ARCHIVE}")),
        ),
    ];
    for (label, bad) in cases {
        let err = Lockfile::parse_toml(&bad).unwrap_err();
        assert_eq!(err.code, "E0171", "{label}: {}", err.message);
    }
}

/// Every file and directory under `dir`, relative to it.
fn tree_entries(dir: &Path) -> BTreeSet<PathBuf> {
    let mut out = BTreeSet::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            out.insert(p.strip_prefix(dir).unwrap().to_path_buf());
            if p.is_dir() {
                stack.push(p);
            }
        }
    }
    out
}

/// Package names become vendor directory names, so a name that is not a plain identifier
/// is refused when its manifest is parsed, and vendoring writes nothing anywhere.
#[test]
fn package_names_that_could_leave_vendor_are_refused() {
    for bad in [
        "../evil", "a/b", "..", "Evil", "-a", "a-", "a--b", "a b", "",
    ] {
        let toml = format!("[package]\nname = \"{}\"\n", bad);
        let err = TroutManifest::parse_toml(&toml).unwrap_err();
        assert_eq!(err.code, "E0149", "{bad}: {}", err.message);
        assert!(err.message.contains("invalid"), "{bad}: {}", err.message);
        let dep = format!(
            "[package]\nname = \"app\"\n[dependencies]\nx = {{ path = \"../x\", package = \"{bad}\" }}\n"
        );
        let err = TroutManifest::parse_toml(&dep).unwrap_err();
        assert_eq!(err.code, "E0149", "{bad}: {}", err.message);
    }
    for good in ["a", "shared_math", "trout-http", "a1-b2", "0day"] {
        TroutManifest::parse_toml(&format!("[package]\nname = \"{good}\"\n")).unwrap();
    }

    // A path dependency whose own manifest names it `../evil`.
    let base = fresh_temp_dir("evil_name");
    let ws = base.join("ws");
    write_pkg(
        &ws,
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n\n[dependencies]\nevil = { path = \"../evil\" }\n",
        "main.tr",
        "fn main() -> i64 { 0 }\n",
    );
    write_pkg(
        &base.join("evil"),
        "[package]\nname = \"../evil\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n",
        "lib.tr",
        "pub fn one() -> i64 { 1 }\n",
    );
    let before = tree_entries(&base);
    let err = vendor_workspace(&ws, None, &ResolveOptions::default()).unwrap_err();
    assert_eq!(err.code, "E0149", "{}", err.message);
    assert!(err.message.contains("../evil"), "{}", err.message);
    assert_eq!(tree_entries(&base), before, "nothing written anywhere");
    let _ = fs::remove_dir_all(&base);
}

/// A vendor stage lives under `<workspace>/target/`, which no tree hash covers, so a crash
/// that leaves it behind does not change any `source_hash`; vendoring creates nothing
/// outside the workspace root and leaves no staging behind.
#[test]
fn vendor_staging_is_under_target_and_outside_every_tree_hash() {
    let base = fresh_temp_dir("stage_out");
    let ws = base.join("ws");
    write_pkg(
        &ws,
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n\n[dependencies]\nleaf = { path = \"../leaf\" }\n",
        "main.tr",
        "fn main() -> i64 { 0 }\n",
    );
    write_pkg(
        &base.join("leaf"),
        "[package]\nname = \"leaf\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n",
        "lib.tr",
        "pub fn one() -> i64 { 1 }\n",
    );
    let opts = ResolveOptions::default();
    let resolved = resolve_workspace(&ws, &opts).unwrap();
    let root_hash = resolved.packages["app"].source_hash.clone();
    let root = resolved.root_dir.clone();
    assert!(!root.join("target").exists());

    // Simulate a crash mid-vendor: the stage is never committed nor dropped.
    let stage = VendorStage::build(&resolved, &root.join("vendor")).unwrap();
    let staging = stage.path().to_path_buf();
    std::mem::forget(stage);
    assert!(staging.join("leaf-0.1.0").is_dir());
    assert_eq!(staging.parent(), Some(root.join("target").as_path()));
    let again = resolve_workspace(&ws, &opts).unwrap();
    assert_eq!(again.packages["app"].source_hash, root_hash);
    fs::remove_dir_all(&staging).unwrap();

    // Vendor twice (the second replaces the first): nothing outside the workspace root.
    let outside: BTreeSet<PathBuf> = tree_entries(&base)
        .into_iter()
        .filter(|p| !p.starts_with("ws"))
        .collect();
    vendor_workspace(&ws, None, &opts).unwrap();
    vendor_workspace(&ws, None, &opts).unwrap();
    let now: BTreeSet<PathBuf> = tree_entries(&base)
        .into_iter()
        .filter(|p| !p.starts_with("ws"))
        .collect();
    assert_eq!(now, outside);
    let leftovers: Vec<_> = fs::read_dir(root.join("target")).unwrap().collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    assert!(root.join("vendor/leaf-0.1.0").is_dir());
    let _ = fs::remove_dir_all(&base);
}

/// A cloned workspace may ship `target` as a symlink to anywhere: vendoring refuses it
/// (`E0150`) and creates, renames or removes nothing outside the workspace.
#[cfg(unix)]
#[test]
fn vendor_refuses_a_symlinked_target() {
    let base = fresh_temp_dir("stage_symlink");
    let ws = base.join("ws");
    write_pkg(
        &ws,
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n\n[dependencies]\nleaf = { path = \"../leaf\" }\n",
        "main.tr",
        "fn main() -> i64 { 0 }\n",
    );
    write_pkg(
        &base.join("leaf"),
        "[package]\nname = \"leaf\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n",
        "lib.tr",
        "pub fn one() -> i64 { 1 }\n",
    );
    let elsewhere = base.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, ws.join("target")).unwrap();
    let opts = ResolveOptions::default();
    let err = vendor_workspace(&ws, None, &opts).unwrap_err();
    assert_eq!(err.code, "E0150", "{}", err.message);
    assert!(err.message.contains("target"), "{}", err.message);
    let left: Vec<_> = fs::read_dir(&elsewhere).unwrap().collect();
    assert!(left.is_empty(), "created outside the workspace: {left:?}");
    assert!(!ws.join("vendor").exists());

    // A dangling symlink is refused too, and never followed to create its target.
    fs::remove_file(ws.join("target")).unwrap();
    let missing = base.join("missing");
    std::os::unix::fs::symlink(&missing, ws.join("target")).unwrap();
    let err = vendor_workspace(&ws, None, &opts).unwrap_err();
    assert_eq!(err.code, "E0150", "{}", err.message);
    assert!(!missing.exists());
    let _ = fs::remove_dir_all(&base);
}

/// A path or git entry's `dir` in vendor.toml must name one directory inside `vendor/`.
#[test]
fn vendored_dir_outside_vendor_is_refused() {
    let base = fresh_temp_dir("vendor_dir");
    let ws = base.join("ws");
    write_pkg(
        &ws,
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n\n[dependencies]\nleaf = { path = \"../leaf\" }\n",
        "main.tr",
        "fn main() -> i64 { 0 }\n",
    );
    write_pkg(
        &base.join("leaf"),
        "[package]\nname = \"leaf\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n",
        "lib.tr",
        "pub fn one() -> i64 { 1 }\n",
    );
    let opts = ResolveOptions::default();
    vendor_workspace(&ws, None, &opts).unwrap();
    let index_path = ws.join("vendor/vendor.toml");
    let index = fs::read_to_string(&index_path).unwrap();
    assert!(index.contains("dir = \"leaf-0.1.0\""), "{index}");
    resolve_workspace(&ws, &opts).unwrap();
    let abs = base.join("leaf").display().to_string();
    for bad in ["../../leaf", "a/b", "", ".", "..", abs.as_str()] {
        let edited = index.replace(
            "dir = \"leaf-0.1.0\"",
            &format!("dir = \"{}\"", bad.replace('\\', "\\\\")),
        );
        fs::write(&index_path, edited).unwrap();
        let err = resolve_workspace(&ws, &opts).unwrap_err();
        assert_eq!(err.code, "E0149", "{bad}: {}", err.message);
        assert!(err.message.contains("`dir`"), "{bad}: {}", err.message);
    }
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn directory_module_has_the_same_owner_directly_and_through_a_dependency_alias() {
    let base = fresh_temp_dir("directory_module");
    let library = base.join("library");
    write_pkg(
        &library,
        "[package]\nname = \"toolkit\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n",
        "lib.tr",
        "use widgets\npub fn direct() -> i64 { widgets::value() }\n",
    );
    fs::create_dir_all(library.join("src/widgets")).unwrap();
    fs::write(
        library.join("src/widgets/mod.tr"),
        "pub fn value() -> i64 { 7 }\n",
    )
    .unwrap();
    fs::write(
        library.join("src/widgets/mod.spec.tr"),
        "pub fn default_value() -> i64 { 9 }\n",
    )
    .unwrap();
    let app = base.join("app");
    write_pkg(
        &app,
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n\n[dependencies]\nkit = { path = \"../library\", package = \"toolkit\" }\n",
        "main.tr",
        "use kit::widgets as ui\nuse kit::widgets::default_value as default_count\nfn main() -> i64 { ui::value() + default_count() }\n",
    );
    let opts = ResolveOptions {
        cache_dir: Some(base.join("cache")),
        ..ResolveOptions::default()
    };
    for root in [&library, &app] {
        let project = resolve_project_with_options(root, &opts).unwrap();
        let index = trout_check::identity::IndexContext::project(&project)
            .unwrap()
            .index(
                project
                    .files
                    .iter()
                    .map(|(path, src, ast)| (path.as_path(), src.as_str(), ast)),
            )
            .unwrap();
        for name in ["value", "default_value"] {
            let decl = index
                .declarations()
                .iter()
                .find(|d| d.id.name.name == name)
                .unwrap();
            assert_eq!(decl.id.name.module.package.name, "toolkit");
            assert_eq!(decl.id.name.module.segments, ["widgets"]);
        }
        let files: Vec<_> = project.files.into_iter().map(|(_, _, ast)| ast).collect();
        let checked = check_workspace_with_policy(
            &files,
            &[],
            &project.package_policy,
            CheckOptions::default(),
        );
        assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
        if root == &app {
            let main = files
                .iter()
                .find(|file| file.package_id.as_deref() == Some("app"))
                .unwrap();
            let text = trout_syntax::format_file(main);
            for name in ["value", "default_value"] {
                let expected =
                    trout_check::pkg::bind::qualified_pkg_symbol("toolkit::widgets", name);
                assert!(text.contains(&expected), "{text}");
            }
        }
    }
    fs::remove_dir_all(base).unwrap();
}
