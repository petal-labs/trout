//! `trout verify` has no Tier 1: no `--emit-proofs`, a dependency's `proofs/` folder is never
//! read, and the per-package counts name only proven obligations and trust exemptions.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use trout_kernel::JsonVal;
use trout_lsp::json_rpc::parse_json;

/// Proven by Tier 0.
const INC_SRC: &str =
    "pub fn inc(x: i64) -> i64\n  req x >= 0 && x <= 1000\n  ens ret == x + 1\n{\n    x + 1\n}\n";
/// Proven by Tier 0.
const DOUBLE_SRC: &str = "pub fn double(x: i64) -> i64\n  req x >= 0 && x <= 1000\n  ens ret == x + x\n{\n    x + x\n}\n";

struct Sandbox {
    dir: PathBuf,
}

impl Sandbox {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "trout_verify_no_tier1_{label}_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("home")).unwrap();
        Self {
            dir: dir.canonicalize().unwrap(),
        }
    }

    /// Writes package `name` with `src` as its entry and `deps` as path dependencies, and
    /// returns its manifest path.
    fn package(&self, name: &str, src: &str, deps: &[&str]) -> PathBuf {
        let root = self.dir.join(name);
        fs::create_dir_all(root.join("src")).unwrap();
        let mut toml =
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n");
        if !deps.is_empty() {
            toml.push_str("\n[dependencies]\n");
            for dep in deps {
                toml.push_str(&format!("{dep} = {{ path = \"../{dep}\" }}\n"));
            }
        }
        fs::write(root.join("trout.toml"), toml).unwrap();
        fs::write(root.join("src").join("lib.tr"), src).unwrap();
        root.join("trout.toml")
    }

    /// A root package `app` with a path dependency `dep`, each with one proven function.
    /// Returns the root manifest.
    fn two_packages(&self) -> PathBuf {
        self.package("dep", INC_SRC, &[]);
        self.package("app", DOUBLE_SRC, &["dep"])
    }

    fn trout(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_trout"))
            .args(args)
            .env("HOME", self.dir.join("home"))
            .env("TROUT_CACHE_DIR", self.dir.join("global_cache"))
            .output()
            .expect("trout binary failed to start")
    }

    /// `trout verify --json --manifest <manifest>` on a cold proof cache.
    fn verify_json(&self, manifest: &Path) -> (Output, JsonVal) {
        let _ = fs::remove_dir_all(self.dir.join("global_cache"));
        let out = self.trout(&["verify", "--json", "--manifest", manifest.to_str().unwrap()]);
        let json = parse_json(&String::from_utf8_lossy(&out.stdout)).unwrap_or_else(|e| {
            panic!(
                "verify --json printed no JSON ({e}):\n{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (out, json)
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn field<'a>(json: &'a JsonVal, key: &str) -> Option<&'a JsonVal> {
    match json {
        JsonVal::Object(o) => o.get(key),
        _ => None,
    }
}

#[test]
fn emit_proofs_is_an_unknown_option() {
    let sb = Sandbox::new("emit");
    let file = sb.dir.join("inc.tr");
    fs::write(&file, INC_SRC).unwrap();
    let out_dir = sb.dir.join("out");
    let out = sb.trout(&[
        "verify",
        file.to_str().unwrap(),
        "--emit-proofs",
        out_dir.to_str().unwrap(),
    ]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "--emit-proofs was accepted:\n{stderr}"
    );
    assert!(stderr.contains("--emit-proofs"), "{stderr}");
    assert!(
        !out_dir.exists(),
        "--emit-proofs wrote {}",
        out_dir.display()
    );
}

#[test]
fn dependency_proofs_folder_is_ignored() {
    let sb = Sandbox::new("proofs");
    let manifest = sb.two_packages();
    let proofs = sb.dir.join("dep").join("proofs");
    fs::create_dir_all(&proofs).unwrap();
    fs::write(proofs.join("garbage.alethe"), "not a cert").unwrap();

    let (out, with_proofs) = sb.verify_json(&manifest);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "verify failed:\n{stderr}");
    assert!(
        field(&with_proofs, "bundle_diagnostics").is_none(),
        "{with_proofs:?}"
    );
    assert!(
        !stderr.contains("V0105") && !stderr.contains("V0106"),
        "{stderr}"
    );

    fs::remove_dir_all(&proofs).unwrap();
    let (out, without_proofs) = sb.verify_json(&manifest);
    assert!(out.status.success());
    for key in ["verified", "reports", "package_counts"] {
        assert_eq!(
            field(&with_proofs, key),
            field(&without_proofs, key),
            "`{key}` depends on the dependency's proofs/ folder"
        );
    }
}

#[test]
fn multi_package_counts_use_the_new_line() {
    let sb = Sandbox::new("counts");
    let manifest = sb.two_packages();
    let out = sb.trout(&["verify", "--manifest", manifest.to_str().unwrap()]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stdout}\n{stderr}");
    let dep_line = stdout
        .lines()
        .find(|l| l.starts_with("dep: "))
        .unwrap_or_else(|| panic!("no `dep` counts line:\n{stdout}"));
    let (proven, rest) = dep_line["dep: ".len()..].split_once('/').unwrap();
    assert!(proven.parse::<usize>().unwrap() > 0, "{dep_line}");
    assert_eq!(
        rest,
        format!("{proven} proven, 0 trust-exempt"),
        "{dep_line}"
    );
    for text in [&stdout, &stderr] {
        assert!(
            !text.contains("cvc5") && !text.contains("bundled"),
            "{text}"
        );
    }
}
