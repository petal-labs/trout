//! Issue #30: a bundled certificate counts only for the obligation it proves.
//!
//! These end-to-end tests run `trout verify` over path-dependency workspaces. No real Trout
//! function is provable by Tier 1 today (its escalated VC is satisfiable over the reals), so
//! they check what must never happen: a forged or another package's certificate proving an
//! obligation, the proof cache replaying a bundled verdict or answering differently from a
//! cold run, and `--emit-proofs` reading the cache. cvc5 is a script that saves each VC it is
//! given and answers `unknown`.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use trout_check::VerifierPolicy;
use trout_kernel::JsonVal;
use trout_lsp::json_rpc::parse_json;
use trout_verify::tier1::{canonical_vc, vc_key};

/// Satisfiable over the reals (`x = y = 1/2`) but not over the integers, so its postcondition
/// escalates to Tier 1 and stays `unknown` without a proof.
const GAP_SRC: &str = "pub fn gap(x: i64, y: i64) -> i64\n  req x + y == 1 && x - y == 0\n  ens ret == 7\n{\n    5\n}\n";
/// Proven by Tier 0.
const INC_SRC: &str =
    "pub fn inc(x: i64) -> i64\n  req x >= 0 && x <= 1000\n  ens ret == x + 1\n{\n    x + 1\n}\n";
/// A kernel-valid certificate of a contradiction no Trout VC asserts.
const UNRELATED_CERT: &str = "(assume h1 (not (= 0 0)))\n(step t1 (= 0 0) :rule refl)\n(step t2 (cl) :rule resolution :premises (h1 t1))";

struct Sandbox {
    dir: PathBuf,
}

impl Sandbox {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "trout_bundle_obligations_{label}_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("home")).unwrap();
        fs::create_dir_all(dir.join("vcs")).unwrap();
        // Paths are reported canonicalized (`/var` is `/private/var` on macOS).
        let dir = dir.canonicalize().unwrap();
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'This is cvc5 version 1.3.2 [fake]'; exit 0; fi\nn=0\nwhile [ -e '{vcs}/'$n.smt2 ]; do n=$((n+1)); done\n/bin/cat > '{vcs}/'$n.smt2\necho unknown\n",
            vcs = dir.join("vcs").display()
        );
        let bin = dir.join("cvc5");
        fs::write(&bin, script).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        Self { dir }
    }

    /// Writes package `name` with `src` as its entry and `deps` as path dependencies, and
    /// returns its manifest path.
    fn package(&self, name: &str, entry: &str, src: &str, deps: &[&str]) -> PathBuf {
        let root = self.dir.join(name);
        fs::create_dir_all(root.join("src")).unwrap();
        let mut toml =
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nentry = \"src/{entry}\"\n");
        if !deps.is_empty() {
            toml.push_str("\n[dependencies]\n");
            for dep in deps {
                toml.push_str(&format!("{dep} = {{ path = \"../{dep}\" }}\n"));
            }
        }
        fs::write(root.join("trout.toml"), toml).unwrap();
        fs::write(root.join("src").join(entry), src).unwrap();
        root.join("trout.toml")
    }

    fn trout(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_trout"))
            .args(args)
            .env("TROUT_CVC5", self.dir.join("cvc5"))
            .env("HOME", self.dir.join("home"))
            .env("TROUT_CACHE_DIR", self.dir.join("global_cache"))
            .output()
            .expect("trout binary failed to start")
    }

    /// `trout verify --json` with the proof cache at `<sandbox>/proof_cache`.
    fn verify_json(&self, manifest: &Path, extra: &[&str]) -> (Output, JsonVal) {
        let cache = self.dir.join("proof_cache");
        let mut args = vec![
            "verify",
            "--json",
            "--cache-dir",
            cache.to_str().unwrap(),
            "--manifest",
            manifest.to_str().unwrap(),
        ];
        args.extend_from_slice(extra);
        let out = self.trout(&args);
        let json = parse_json(&String::from_utf8_lossy(&out.stdout)).unwrap_or_else(|e| {
            panic!(
                "verify --json printed no JSON ({e}):\n{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (out, json)
    }

    /// The `vc_key`s of the VCs cvc5 was given since the last call.
    fn take_vc_keys(&self) -> Vec<String> {
        let mut keys = Vec::new();
        for entry in fs::read_dir(self.dir.join("vcs")).unwrap() {
            let path = entry.unwrap().path();
            let vc = fs::read_to_string(&path).unwrap();
            keys.push(vc_key(
                &canonical_vc(&vc).unwrap(),
                &VerifierPolicy::default(),
            ));
            fs::remove_file(path).unwrap();
        }
        keys.sort();
        keys.dedup();
        keys
    }

    /// The key of the one VC that verifying `manifest` escalates to cvc5.
    fn escalated_key(&self, manifest: &Path) -> String {
        let _ = self.take_vc_keys();
        let _ = self.trout(&["verify", "--json", "--manifest", manifest.to_str().unwrap()]);
        let keys = self.take_vc_keys();
        assert_eq!(keys.len(), 1, "expected one escalated VC: {keys:?}");
        keys[0].clone()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Writes a v2 bundle file `proofs/<key>.alethe` holding `cert` into package `pkg_root`.
fn write_bundle(pkg_root: &Path, key: &str, symbol: &str, cert: &str) -> PathBuf {
    let proofs = pkg_root.join("proofs");
    fs::create_dir_all(&proofs).unwrap();
    let path = proofs.join(format!("{key}.alethe"));
    fs::write(
        &path,
        format!(
            "; trout-proof-bundle-v2\n; vc_sha256: {key}\n; package: forged\n; symbol: {symbol}\n{cert}\n"
        ),
    )
    .unwrap();
    path
}

fn get<'a>(v: &'a JsonVal, key: &str) -> &'a JsonVal {
    match v {
        JsonVal::Object(m) => m
            .get(key)
            .unwrap_or_else(|| panic!("no `{key}` in {}", v.to_pretty_string())),
        _ => panic!("not an object: {}", v.to_pretty_string()),
    }
}

fn items(v: &JsonVal) -> &[JsonVal] {
    match v {
        JsonVal::Array(a) => a,
        _ => panic!("not an array: {}", v.to_pretty_string()),
    }
}

fn text(v: &JsonVal) -> &str {
    match v {
        JsonVal::Str(s) => s,
        _ => panic!("not a string: {}", v.to_pretty_string()),
    }
}

fn int(v: &JsonVal) -> i128 {
    match v {
        JsonVal::Int(i) => *i,
        _ => panic!("not an integer: {}", v.to_pretty_string()),
    }
}

fn report<'a>(json: &'a JsonVal, symbol: &str) -> &'a JsonVal {
    items(get(json, "reports"))
        .iter()
        .find(|r| text(get(r, "symbol")) == symbol)
        .unwrap_or_else(|| panic!("no report for `{symbol}`: {}", json.to_pretty_string()))
}

/// The bundle diagnostics as `(severity, code, package, path)`.
fn bundle_diagnostics(json: &JsonVal) -> Vec<(String, String, String, PathBuf)> {
    items(get(json, "bundle_diagnostics"))
        .iter()
        .map(|d| {
            (
                text(get(d, "severity")).to_string(),
                text(get(d, "code")).to_string(),
                text(get(d, "package")).to_string(),
                PathBuf::from(text(get(d, "path"))),
            )
        })
        .collect()
}

fn assert_not_proven(json: &JsonVal, symbol: &str) {
    let r = report(json, symbol);
    assert_ne!(text(get(r, "status")), "proven", "{}", r.to_pretty_string());
    assert!(
        items(get(r, "obligations"))
            .iter()
            .all(|o| text(get(o, "status")) != "proven"),
        "{}",
        r.to_pretty_string()
    );
}

/// The verdicts and counts of a run: everything but the cache metrics.
fn verdicts(json: &JsonVal) -> JsonVal {
    let JsonVal::Object(m) = json else {
        panic!("not an object")
    };
    let mut m = m.clone();
    m.remove("disk_proof_hits");
    m.remove("disk_proof_writes");
    JsonVal::Object(m)
}

#[test]
fn forged_dependency_certificate_never_proves() {
    let sb = Sandbox::new("forged");
    sb.package("calc", "lib.tr", GAP_SRC, &[]);
    let app = sb.package(
        "app",
        "main.tr",
        "use calc\npub fn main() -> i64 { 0 }\n",
        &["calc"],
    );
    let key = sb.escalated_key(&app);
    let forged = write_bundle(&sb.dir.join("calc"), &key, "gap", UNRELATED_CERT);

    let (out, json) = sb.verify_json(&app, &["--strict"]);
    assert!(!out.status.success());
    assert_not_proven(&json, "pkg__calc__gap");
    assert_eq!(
        bundle_diagnostics(&json),
        [(
            "error".into(),
            "V0106".into(),
            "calc".into(),
            forged.clone()
        )]
    );

    let text_out = sb.trout(&["verify", "--strict", "--manifest", app.to_str().unwrap()]);
    assert!(!text_out.status.success());
    let stderr = String::from_utf8_lossy(&text_out.stderr);
    assert!(
        stderr.contains(&format!("error[V0106] {}: ", forged.display())),
        "{stderr}"
    );
}

#[test]
fn cross_package_identical_vc_not_shared() {
    let sb = Sandbox::new("cross");
    sb.package("a", "lib.tr", GAP_SRC, &[]);
    sb.package("b", "lib.tr", GAP_SRC, &[]);
    let app = sb.package(
        "app",
        "main.tr",
        "use a\nuse b\npub fn main() -> i64 { 0 }\n",
        &["a", "b"],
    );
    let key = sb.escalated_key(&app);
    let shipped = write_bundle(&sb.dir.join("a"), &key, "gap", UNRELATED_CERT);

    let (out, json) = sb.verify_json(&app, &[]);
    assert!(!out.status.success());
    assert_not_proven(&json, "pkg__a__gap");
    assert_not_proven(&json, "pkg__b__gap");
    // Only `a`'s own VC looked its certificate up: `b`'s identical VC never saw it.
    assert_eq!(
        bundle_diagnostics(&json),
        [("error".into(), "V0106".into(), "a".into(), shipped)]
    );
}

#[test]
fn warm_equals_cold_with_and_without_bundle() {
    let sb = Sandbox::new("warm");
    let calc = sb.package("calc", "lib.tr", &format!("{INC_SRC}{GAP_SRC}"), &[]);
    let app = sb.package(
        "app",
        "main.tr",
        "use calc\npub fn main() -> i64 { calc::inc(1) }\n",
        &["calc"],
    );
    let key = sb.escalated_key(&app);
    write_bundle(&sb.dir.join("calc"), &key, "gap", UNRELATED_CERT);

    // With the bundle: the rejected certificate is looked up on every run, never cached.
    let (_, cold) = sb.verify_json(&app, &[]);
    let (_, warm) = sb.verify_json(&app, &[]);
    assert_eq!(verdicts(&cold), verdicts(&warm));
    assert_not_proven(&warm, "pkg__calc__gap");
    assert_eq!(int(get(&warm, "disk_proof_hits")), 0);
    assert_eq!(bundle_diagnostics(&warm).len(), 1);

    // Without it: both runs report `unknown`.
    fs::remove_dir_all(sb.dir.join("calc/proofs")).unwrap();
    let (_, cold) = sb.verify_json(&app, &[]);
    let (_, warm) = sb.verify_json(&app, &[]);
    assert_eq!(verdicts(&cold), verdicts(&warm));
    assert_eq!(
        text(get(report(&warm, "pkg__calc__gap"), "status")),
        "unknown"
    );
    assert!(bundle_diagnostics(&warm).is_empty());

    // A fully proven workspace is answered from the cache even when a bundle is present,
    // with the same obligations, counts and bundle diagnostics as the cold run.
    fs::write(calc.parent().unwrap().join("src/lib.tr"), INC_SRC).unwrap();
    write_bundle(&sb.dir.join("calc"), &key, "gap", UNRELATED_CERT);
    let legacy = sb.dir.join("calc/proofs/inc.alethe");
    fs::write(
        &legacy,
        "; trout-proof-bundle-v1\n; package: calc\n; symbol: inc\n",
    )
    .unwrap();
    let (cold_out, cold) = sb.verify_json(&app, &[]);
    assert!(cold_out.status.success(), "{}", cold.to_pretty_string());
    let (_, warm) = sb.verify_json(&app, &[]);
    assert!(
        int(get(&warm, "disk_proof_hits")) > 0,
        "{}",
        warm.to_pretty_string()
    );
    assert_eq!(verdicts(&cold), verdicts(&warm));
    assert!(int(get(&warm, "total_obligations")) > 0);
    assert_eq!(
        bundle_diagnostics(&warm),
        [("warning".into(), "V0105".into(), "calc".into(), legacy)]
    );

    // Changing the bundle is a cold run again.
    write_bundle(&sb.dir.join("calc"), &"0".repeat(64), "gap", UNRELATED_CERT);
    let (_, changed) = sb.verify_json(&app, &[]);
    assert_eq!(int(get(&changed, "disk_proof_hits")), 0);
}

#[test]
fn emit_proofs_forces_cold_run() {
    let sb = Sandbox::new("emit");
    let calc = sb.package("calc", "lib.tr", INC_SRC, &[]);
    let _ = sb.verify_json(&calc, &[]);
    let (_, warm) = sb.verify_json(&calc, &[]);
    assert!(
        int(get(&warm, "disk_proof_hits")) > 0,
        "{}",
        warm.to_pretty_string()
    );

    let out_dir = sb.dir.join("emitted");
    let (out, emitted) = sb.verify_json(&calc, &["--emit-proofs", out_dir.to_str().unwrap()]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(int(get(&emitted, "disk_proof_hits")), 0);
    assert_eq!(verdicts(&warm), verdicts(&emitted));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("no Tier 1 certificates to export"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!out_dir.exists());
}

/// The `package_counts` entry of `package` as `[obligations, tier0, local, bundled, refuted,
/// unknown, trust_exempt, tier1_vcs_bundled, tier1_vcs_local]`.
fn package_counts(json: &JsonVal, package: &str) -> [i128; 9] {
    let entry = items(get(json, "package_counts"))
        .iter()
        .find(|c| text(get(c, "package")) == package)
        .unwrap_or_else(|| panic!("no counts for `{package}`: {}", json.to_pretty_string()));
    [
        "obligations",
        "proven_tier0",
        "proven_local_tier1",
        "proven_bundled",
        "refuted",
        "unknown",
        "trust_exempt",
        "tier1_vcs_bundled",
        "tier1_vcs_local",
    ]
    .map(|k| int(get(entry, k)))
}

#[test]
fn package_counts_in_json() {
    let sb = Sandbox::new("counts");
    sb.package("calc", "lib.tr", &format!("{INC_SRC}{GAP_SRC}"), &[]);
    let app = sb.package(
        "app",
        "main.tr",
        "use calc\npub fn main() -> i64 { calc::inc(1) }\n",
        &["calc"],
    );
    let (_, cold) = sb.verify_json(&app, &[]);
    let (_, warm) = sb.verify_json(&app, &[]);
    assert_eq!(verdicts(&cold), verdicts(&warm));

    let calc = package_counts(&cold, "calc");
    // `inc` is proven by Tier 0; `gap`'s escalated postcondition stays unknown.
    assert!(calc[1] >= 1 && calc[5] == 1, "{calc:?}");
    assert_eq!(calc[0], calc[1] + calc[5], "{calc:?}");
    assert_eq!(calc[2..5], [0, 0, 0]);
    assert_eq!(calc[6..], [0, 0, 0]);
    let app_counts = package_counts(&cold, "app");
    assert_eq!(app_counts[0], app_counts[1], "{app_counts:?}");
    assert!(app_counts[0] >= 1);
    // The counts add up to the run's total.
    let total: i128 = items(get(&cold, "package_counts"))
        .iter()
        .map(|c| int(get(c, "obligations")))
        .sum();
    assert_eq!(total, int(get(&cold, "total_obligations")));

    // Text output lists each package once there is more than one.
    let out = sb.trout(&["verify", "--manifest", app.to_str().unwrap()]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(&format!(
            "calc: {}/{} proven (tier0 {}, cvc5 0, bundled 0), 0 trust-exempt",
            calc[1], calc[0], calc[1]
        )),
        "{stdout}"
    );
    assert!(stdout.contains("app: "), "{stdout}");
}

#[test]
fn workspace_members_own_their_counts_and_exemptions() {
    let sb = Sandbox::new("members");
    // Both members define `inc`; only `m1` has trusted code.
    sb.package(
        "m1",
        "lib.tr",
        &format!("{INC_SRC}@unverified\npub fn raw() -> i64 {{ 7 }}\n"),
        &[],
    );
    sb.package("m2", "lib.tr", INC_SRC, &[]);
    let app = sb.package(
        "app",
        "main.tr",
        "use m1\nuse m2\npub fn main() -> i64 { m1::inc(1) + m2::inc(1) }\n",
        &["m1", "m2"],
    );
    fs::write(
        sb.dir.join("trout.toml"),
        "[workspace]\nmembers = [\"app\", \"m1\", \"m2\"]\n",
    )
    .unwrap();
    let (out, cold) = sb.verify_json(&app, &[]);
    assert!(out.status.success(), "{}", cold.to_pretty_string());
    let (_, warm) = sb.verify_json(&app, &[]);
    assert!(
        int(get(&warm, "disk_proof_hits")) > 0,
        "{}",
        warm.to_pretty_string()
    );
    assert_eq!(verdicts(&cold), verdicts(&warm));

    let m1 = package_counts(&cold, "m1");
    let m2 = package_counts(&cold, "m2");
    // `raw` has no report and is exempt in `m1` only; each member proves its own `inc`.
    assert_eq!(m1[6], 1, "{}", cold.to_pretty_string());
    assert_eq!(m2[6], 0, "{}", cold.to_pretty_string());
    assert_eq!((m1[0], m1[1]), (m2[0], m2[1]));
    assert!(m1[1] >= 1);
    assert_eq!(package_counts(&cold, "app")[6], 0);
}
