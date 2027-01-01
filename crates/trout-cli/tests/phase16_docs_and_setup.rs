use std::path::PathBuf;
use std::process::Command;
use trout_core::JsonVal;
use trout_lsp::json_rpc::{json_bool, json_obj_get, json_str, parse_json};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn trout_bin() -> &'static str {
    env!("CARGO_BIN_EXE_trout")
}

#[test]
fn trout_version_prints_v020() {
    let out = Command::new(trout_bin())
        .arg("--version")
        .output()
        .expect("run trout --version");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.trim().starts_with("trout 0.2."),
        "expected trout 0.2.x, got {stdout}"
    );
}

#[test]
fn trout_doc_generates_markdown_and_html_for_stdlib_and_project_demo() {
    let root = repo_root();
    let tmp = std::env::temp_dir().join(format!("trout_doc_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let md_dir = tmp.join("std_md");
    let html_dir = tmp.join("demo_html");

    // 1. Markdown docs for `std/*.tr` with `--json`
    let std_files: Vec<PathBuf> = std::fs::read_dir(root.join("std"))
        .unwrap()
        .filter_map(|e| {
            let p = e.ok()?.path();
            (p.extension().and_then(|s| s.to_str()) == Some("tr")).then_some(p)
        })
        .collect();
    assert!(std_files.len() >= 14);

    let mut cmd = Command::new(trout_bin());
    cmd.args(["doc", "--format", "markdown", "--no-verify", "--json", "-o"])
        .arg(&md_dir);
    for f in &std_files {
        cmd.arg(f);
    }
    let out = cmd.output().expect("run trout doc on std/");
    assert!(
        out.status.success(),
        "trout doc std/ failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed = parse_json(std::str::from_utf8(&out.stdout).unwrap()).unwrap();
    let JsonVal::Array(mods) = json_obj_get(&parsed, "modules").unwrap() else {
        panic!("expected modules array");
    };
    assert_eq!(mods.len(), std_files.len());
    assert!(md_dir.join("index.md").is_file());
    let json_doc = std::fs::read_to_string(md_dir.join("std__json.md")).unwrap();
    assert!(json_doc.contains("std::json::parse"));
    assert!(json_doc.contains("Result[Value, JsonError]"));
    assert!(json_doc.contains("! Alloc(p)"));
    assert!(
        !json_doc.contains("std__json__"),
        "doc output should demangle std__ prefixes:\n{json_doc}"
    );

    // 2. HTML docs with live formal verification badges for `examples/project_demo/trout.toml`
    let demo = root.join("examples/project_demo/trout.toml");
    let out_html = Command::new(trout_bin())
        .args([
            "doc",
            "--include-private",
            "--format",
            "html",
            "--json",
            "-o",
        ])
        .arg(&html_dir)
        .args(["--manifest"])
        .arg(&demo)
        .output()
        .expect("run trout doc html on project_demo");
    assert!(
        out_html.status.success(),
        "trout doc html failed:\n{}",
        String::from_utf8_lossy(&out_html.stderr)
    );
    assert!(html_dir.join("index.html").is_file());
    let ledger_html = std::fs::read_to_string(html_dir.join("ledger.html")).unwrap();
    assert!(ledger_html.contains("Account::credit"));
    assert!(ledger_html.contains("○ 0 obligations"));
    assert!(!ledger_html.contains("✓ proven"));
    let main_html = std::fs::read_to_string(html_dir.join("main.html")).unwrap();
    assert!(main_html.contains("double_slice"));
    assert!(main_html.contains("! Alloc(p)"));

    // 3. Separate spec/impl contract extraction on `examples/prefix_sums`
    let out_prefix = Command::new(trout_bin())
        .args(["doc", "--format", "markdown"])
        .arg(root.join("examples/prefix_sums/prefix.spec.tr"))
        .arg(root.join("examples/prefix_sums/prefix.tr"))
        .output()
        .expect("run trout doc on prefix_sums");
    assert!(out_prefix.status.success());
    let prefix_md = String::from_utf8_lossy(&out_prefix.stdout);
    assert!(prefix_md.contains("math.prefix::prefix_sums"));
    assert!(prefix_md.contains("✓ proven ("));
    assert!(prefix_md.contains("req xs.len <= 1_000_000"));
    assert!(prefix_md.contains("! Alloc(p)"));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn trout_doctor_json_reports_toolchain_runtime_compiler_and_thinlto() {
    let out = Command::new(trout_bin())
        .args(["doctor", "--json"])
        .output()
        .expect("run trout doctor --json");
    assert!(
        out.status.success(),
        "trout doctor failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let doc = parse_json(std::str::from_utf8(&out.stdout).unwrap()).unwrap();
    assert_eq!(json_obj_get(&doc, "ok").and_then(json_bool), Some(true));
    assert!(
        json_obj_get(&doc, "version")
            .and_then(json_str)
            .is_some_and(|v| v.starts_with("0.2."))
    );
    let stdlib = json_obj_get(&doc, "stdlib").unwrap();
    assert_eq!(json_obj_get(stdlib, "ok").and_then(json_bool), Some(true));
    let rt = json_obj_get(&doc, "runtime_archive").unwrap();
    assert_eq!(json_obj_get(rt, "ok").and_then(json_bool), Some(true));
    let cc = json_obj_get(&doc, "c_compiler").unwrap();
    assert_eq!(json_obj_get(cc, "ok").and_then(json_bool), Some(true));
    assert!(json_obj_get(&doc, "thin_lto").is_some());
}

/// Collects the object keys at every depth of `v` that mention `needle`.
fn keys_containing(v: &JsonVal, needle: &str, out: &mut Vec<String>) {
    match v {
        JsonVal::Object(map) => {
            for (k, child) in map {
                if k.contains(needle) {
                    out.push(k.clone());
                }
                keys_containing(child, needle, out);
            }
        }
        JsonVal::Array(items) => {
            for child in items {
                keys_containing(child, needle, out);
            }
        }
        _ => {}
    }
}

#[test]
fn setup_cvc5_is_an_unknown_component() {
    let home = std::env::temp_dir().join(format!("trout_setup_no_cvc5_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();

    let out = Command::new(trout_bin())
        .args(["setup", "cvc5"])
        .env("HOME", &home)
        .env_remove("TROUT_HOME")
        .output()
        .expect("run trout setup cvc5");
    assert!(!out.status.success(), "`trout setup cvc5` must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("unknown setup component"),
        "expected an unknown-component error, got: {stderr}"
    );
    assert!(
        stderr.contains("sysroot"),
        "expected the error to list `sysroot`, got: {stderr}"
    );
    assert!(
        !home.join(".trout").join("bin").exists(),
        "`trout setup cvc5` must not create ~/.trout/bin"
    );

    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn doctor_json_has_no_cvc5() {
    let out = Command::new(trout_bin())
        .args(["doctor", "--json"])
        .output()
        .expect("run trout doctor --json");
    let doc = parse_json(std::str::from_utf8(&out.stdout).unwrap()).unwrap();
    let mut hits = Vec::new();
    keys_containing(&doc, "cvc5", &mut hits);
    assert!(hits.is_empty(), "doctor JSON still has cvc5 keys: {hits:?}");

    let flag = Command::new(trout_bin())
        .args(["doctor", "--require-cvc5"])
        .output()
        .expect("run trout doctor --require-cvc5");
    assert!(!flag.status.success(), "`--require-cvc5` must be rejected");
    assert!(
        String::from_utf8_lossy(&flag.stderr).contains("unknown `trout doctor` flag"),
        "{}",
        String::from_utf8_lossy(&flag.stderr)
    );
}
