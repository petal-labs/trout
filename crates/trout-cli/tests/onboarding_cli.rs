use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use trout_kernel::JsonVal;
use trout_lsp::json_rpc::{json_bool, json_obj_get, json_str, parse_json};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn trout_bin() -> &'static str {
    env!("CARGO_BIN_EXE_trout")
}

fn fresh_temp_dir(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "trout_onboarding_{label}_{}_{}",
        std::process::id(),
        n
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_in(cwd: &Path, args: &[&str]) -> std::process::Output {
    Command::new(trout_bin())
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("failed running trout {:?}: {e}", args))
}

#[test]
fn manifest_auto_discovery_works_from_cwd_and_nested_dirs_and_excludes_ignored_dirs_in_fmt() {
    let base = fresh_temp_dir("autodiscover");
    let proj = base.join("auto_proj");

    let new_out = run_in(&base, &["new", "auto_proj"]);
    assert!(
        new_out.status.success(),
        "trout new failed:\n{}",
        String::from_utf8_lossy(&new_out.stderr)
    );
    let new_stdout = String::from_utf8_lossy(&new_out.stdout);
    assert!(new_stdout.contains("next: cd auto_proj"), "{new_stdout}");
    assert!(new_stdout.contains("next: trout verify"), "{new_stdout}");
    assert!(new_stdout.contains("next: trout test"), "{new_stdout}");
    assert!(new_stdout.contains("next: trout run"), "{new_stdout}");
    assert!(
        !new_stdout.contains("--manifest"),
        "post-scaffold next hints should be zero-flag:\n{new_stdout}"
    );

    // Create a nested subdirectory inside the project and intentionally unformatted `.tr`
    // files inside ignored directories (`target/`, `.trout-cache/`, `vendor/`).
    let nested = proj.join("src/sub/deep");
    fs::create_dir_all(&nested).unwrap();
    for ignored in ["target", ".trout-cache", "vendor"] {
        let dir = proj.join(ignored);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("messy.tr"), "pub fn   x( ) -> i64 {1}\n").unwrap();
    }

    // All manifest-accepting commands must succeed zero-flag from both project root and nested dir.
    for dir in [&proj, &nested] {
        for args in [
            vec!["fmt", "--check"],
            vec!["check", "--strict"],
            vec!["verify", "--strict"],
            vec!["test"],
            vec!["run"],
            vec!["build"],
            vec!["doc", "--no-verify", "--json"],
            vec!["bench", "--iters", "1", "--json"],
            vec!["spec", "lock"],
            vec!["query", "surface", "--json"],
        ] {
            let out = run_in(dir, &args);
            assert!(
                out.status.success(),
                "`trout {:?}` in {} failed:\nstdout:\n{}\nstderr:\n{}",
                args,
                dir.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    // `trout fmt --check` catches an unformatted project file, and `trout fmt` fixes it
    // without touching files inside `target/`, `.trout-cache/`, or `vendor/`.
    let extra = proj.join("src/extra.tr");
    fs::write(&extra, "pub fn   helper(x: i64) -> i64 {x}\n").unwrap();
    let check_fail = run_in(&nested, &["fmt", "--check"]);
    assert!(
        !check_fail.status.success(),
        "expected fmt --check to flag unformatted src/extra.tr"
    );
    let fmt_fix = run_in(&nested, &["fmt"]);
    assert!(
        fmt_fix.status.success(),
        "expected zero-flag `trout fmt` to format project files:\n{}",
        String::from_utf8_lossy(&fmt_fix.stderr)
    );
    let check_ok = run_in(&nested, &["fmt", "--check"]);
    assert!(check_ok.status.success());
    // Ignored directories must remain untouched
    for ignored in ["target", ".trout-cache", "vendor"] {
        let content = fs::read_to_string(proj.join(ignored).join("messy.tr")).unwrap();
        assert_eq!(content, "pub fn   x( ) -> i64 {1}\n");
    }

    // Outside any `trout.toml`, zero-flag commands fail with a helpful message.
    let empty_dir = fresh_temp_dir("no_manifest");
    for args in [
        vec!["verify"],
        vec!["check"],
        vec!["fmt", "--check"],
        vec!["doc"],
    ] {
        let out = run_in(&empty_dir, &args);
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("trout.toml"),
            "expected helpful trout.toml message for {:?}, got: {stderr}",
            args
        );
    }

    let _ = fs::remove_dir_all(&base);
    let _ = fs::remove_dir_all(&empty_dir);
}

#[test]
fn scaffold_templates_default_cli_lib_and_async_net_verify_and_test_on_both_backends() {
    let base = fresh_temp_dir("templates");
    let expected_ver = format!("v{}", env!("CARGO_PKG_VERSION"));

    // Invalid template is rejected cleanly.
    let bad = run_in(&base, &["new", "bad_proj", "--template", "bogus"]);
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("unknown template"));

    // 1. `default`, `cli`, and `lib` must pass fmt --check, verify --strict, and test on both backends.
    for (tpl, entry_rel, expected_run_substr) in [
        ("default", "src/main.tr", Some("app_default:100")),
        ("cli", "src/main.tr", Some("app_cli: args=")),
        ("lib", "src/lib.tr", None),
    ] {
        let name = format!("app_{tpl}");
        let proj = base.join(&name);
        let out = run_in(&base, &["new", &name, "--template", tpl]);
        assert!(
            out.status.success(),
            "trout new --template {tpl} failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        if expected_run_substr.is_none() {
            assert!(
                !stdout.contains("next: trout run"),
                "lib template should not suggest `trout run`:\n{stdout}"
            );
        } else {
            assert!(stdout.contains("next: trout run"), "{stdout}");
        }

        let manifest = fs::read_to_string(proj.join("trout.toml")).unwrap();
        assert!(
            manifest.contains(&format!("entry = \"{entry_rel}\"")),
            "manifest for {tpl} should use {entry_rel}:\n{manifest}"
        );
        let entry_src = fs::read_to_string(proj.join(entry_rel)).unwrap();
        assert!(
            entry_src.contains(&expected_ver),
            "scaffold comment for {tpl} should include {expected_ver}:\n{entry_src}"
        );

        let fmt = run_in(&proj, &["fmt", "--check"]);
        assert!(
            fmt.status.success(),
            "{tpl} fmt --check failed:\n{}",
            String::from_utf8_lossy(&fmt.stderr)
        );

        let verify = run_in(&proj, &["verify", "--strict"]);
        assert!(
            verify.status.success(),
            "{tpl} verify --strict failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&verify.stdout),
            String::from_utf8_lossy(&verify.stderr)
        );

        for backend in ["cranelift", "llvm"] {
            let test = run_in(&proj, &["test", "--backend", backend, "--json"]);
            assert!(
                test.status.success(),
                "{tpl} test ({backend}) failed:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&test.stdout),
                String::from_utf8_lossy(&test.stderr)
            );
            let parsed = parse_json(std::str::from_utf8(&test.stdout).unwrap()).unwrap();
            assert_eq!(json_obj_get(&parsed, "ok").and_then(json_bool), Some(true));
        }

        if let Some(substr) = expected_run_substr {
            let run = run_in(&proj, &["run"]);
            assert!(
                run.status.success(),
                "{tpl} run failed:\n{}",
                String::from_utf8_lossy(&run.stderr)
            );
            let run_stdout = String::from_utf8_lossy(&run.stdout);
            assert!(
                run_stdout.contains(substr),
                "expected {tpl} run stdout to contain `{substr}`, got `{run_stdout}`"
            );
        }
    }

    // 2. `async-net` template: uses `async scope`, `try_split`, and `@sim_test` with `std::net`.
    let net_proj = base.join("app_async_net");
    let net_new = run_in(&base, &["new", "app_async_net", "--template=async-net"]);
    assert!(
        net_new.status.success(),
        "trout new --template=async-net failed:\n{}",
        String::from_utf8_lossy(&net_new.stderr)
    );
    let net_src = fs::read_to_string(net_proj.join("src/main.tr")).unwrap();
    assert!(net_src.contains(&expected_ver));
    assert!(net_src.contains("async scope"));
    assert!(net_src.contains("try_split"));
    assert!(net_src.contains("@sim_test"));
    assert!(net_src.contains("std::net"));

    assert!(run_in(&net_proj, &["fmt", "--check"]).status.success());
    assert!(run_in(&net_proj, &["check", "--strict"]).status.success());

    let verify_json = run_in(&net_proj, &["verify", "--strict", "--json"]);
    let parsed_v = parse_json(std::str::from_utf8(&verify_json.stdout).unwrap()).unwrap();
    let JsonVal::Array(diags) = json_obj_get(&parsed_v, "check_diagnostics").unwrap() else {
        panic!("expected check_diagnostics array");
    };
    assert!(diags.is_empty(), "unexpected check diagnostics: {diags:?}");

    let JsonVal::Array(reports) = json_obj_get(&parsed_v, "reports").unwrap() else {
        panic!("expected reports array");
    };
    let mut non_proven = Vec::new();
    for r in reports {
        let sym = json_obj_get(r, "symbol").and_then(json_str).unwrap();
        let st = json_obj_get(r, "status").and_then(json_str).unwrap();
        if st != "proven" {
            non_proven.push((sym.to_string(), st.to_string()));
        }
    }
    let verified_fully = verify_json.status.success();
    if trout_verify::smt::discover_cvc5().is_some() {
        assert!(
            verified_fully && non_proven.is_empty(),
            "with cvc5 installed, async-net must fully verify; non-proven: {non_proven:?}"
        );
    } else if !verified_fully {
        // Without cvc5 (before std::net::valid_count Tier 0 fix lands), every user symbol must still
        // prove cleanly; only `std__net__valid_count` may be `unknown`.
        assert_eq!(
            non_proven,
            vec![("std__net__valid_count".to_string(), "unknown".to_string())],
            "only std__net__valid_count may be unknown without cvc5"
        );
    }

    for backend in ["cranelift", "llvm"] {
        let mut args = vec!["test", "--backend", backend, "--json"];
        if !verified_fully {
            args.push("--allow-unverified");
        }
        let test = run_in(&net_proj, &args);
        assert!(
            test.status.success(),
            "async-net test ({backend}) failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&test.stdout),
            String::from_utf8_lossy(&test.stderr)
        );
        let parsed = parse_json(std::str::from_utf8(&test.stdout).unwrap()).unwrap();
        assert_eq!(json_obj_get(&parsed, "ok").and_then(json_bool), Some(true));
    }

    let mut run_args = vec!["run"];
    if !verified_fully {
        run_args.push("--allow-unverified");
    }
    let run_net = run_in(&net_proj, &run_args);
    assert!(
        run_net.status.success(),
        "async-net run failed:\n{}",
        String::from_utf8_lossy(&run_net.stderr)
    );

    // 3. `trout init --template lib` works inside an existing empty directory.
    let init_lib = base.join("init_lib");
    fs::create_dir_all(&init_lib).unwrap();
    let init_out = run_in(&init_lib, &["init", "--template", "lib"]);
    assert!(init_out.status.success());
    assert!(init_lib.join("src/lib.tr").is_file());
    assert!(run_in(&init_lib, &["verify", "--strict"]).status.success());

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn trout_guide_lists_topics_supports_json_and_explains_pool_overhead() {
    let base = fresh_temp_dir("guide");
    let expected_topics = [
        "quickstart",
        "pools",
        "contracts",
        "effects",
        "stdlib",
        "sim",
        "wasm",
        "agents",
    ];

    // Text index lists every topic
    let idx = run_in(&base, &["guide"]);
    assert!(idx.status.success());
    let idx_out = String::from_utf8_lossy(&idx.stdout);
    for topic in expected_topics {
        assert!(
            idx_out.contains(topic),
            "guide index missing `{topic}`:\n{idx_out}"
        );
    }

    // JSON index lists every topic
    let idx_json = run_in(&base, &["guide", "--json"]);
    assert!(idx_json.status.success());
    let parsed_idx = parse_json(std::str::from_utf8(&idx_json.stdout).unwrap()).unwrap();
    let JsonVal::Array(arr) = json_obj_get(&parsed_idx, "topics").unwrap() else {
        panic!("expected topics array");
    };
    assert_eq!(arr.len(), expected_topics.len());

    // Every topic works in both text and --json modes
    for topic in expected_topics {
        let text = run_in(&base, &["guide", topic]);
        assert!(text.status.success(), "guide {topic} failed");
        assert!(!text.stdout.is_empty());

        let js = run_in(&base, &["guide", topic, "--json"]);
        assert!(js.status.success(), "guide {topic} --json failed");
        let parsed = parse_json(std::str::from_utf8(&js.stdout).unwrap()).unwrap();
        assert_eq!(
            json_obj_get(&parsed, "topic").and_then(json_str),
            Some(topic)
        );
        assert!(
            json_obj_get(&parsed, "content")
                .and_then(json_str)
                .is_some_and(|c| !c.is_empty())
        );
    }

    // `pools` topic clearly documents POOL_SLICE_OVERHEAD = 16, 9-byte -> 25 bytes, layout_of[T](n)
    let pools = run_in(&base, &["guide", "pools"]);
    assert!(pools.status.success());
    let pools_text = String::from_utf8_lossy(&pools.stdout);
    assert!(pools_text.contains("POOL_SLICE_OVERHEAD"), "{pools_text}");
    assert!(pools_text.contains("16"), "{pools_text}");
    assert!(pools_text.contains("25"), "{pools_text}");
    assert!(pools_text.contains("layout_of[T](n)"), "{pools_text}");

    // Unknown topic fails cleanly
    let unknown = run_in(&base, &["guide", "nonexistent"]);
    assert!(!unknown.status.success());
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("unknown guide topic"));

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn trout_verify_prints_cvc5_hint_on_unknown_only_when_cvc5_absent_and_not_in_json() {
    let base = fresh_temp_dir("cvc5_hint");
    let sample = base.join("sample.tr");
    fs::write(
        &sample,
        "pub fn clamp(x: i64, lo: i64, hi: i64) -> i64\n  req lo <= hi\n  ens ret >= lo && ret <= hi\n{\n    if x < lo {\n        lo\n    } else if x > hi {\n        hi\n    } else {\n        x\n    }\n}\n",
    )
    .unwrap();

    // 1. Isolate HOME / PATH / TROUT_CVC5 so `discover_cvc5()` is deterministically `None`
    //    even when `cvc5` is installed at `~/.trout/bin/cvc5` on the host.
    let system_cvc5_present =
        Path::new("/opt/homebrew/bin/cvc5").is_file() || Path::new("/usr/local/bin/cvc5").is_file();
    if !system_cvc5_present {
        let isolated_home = base.join("empty_home");
        fs::create_dir_all(&isolated_home).unwrap();
        let out = Command::new(trout_bin())
            .current_dir(&base)
            .env("HOME", &isolated_home)
            .env_remove("USERPROFILE")
            .env_remove("TROUT_CVC5")
            .env("PATH", "")
            .args(["verify", "--rlimit", "0", "sample.tr"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("trout setup cvc5"),
            "expected `trout setup cvc5` hint on stderr when cvc5 absent, got:\n{stderr}"
        );

        // In `--json` mode, output remains strict JSON with no extra hint line.
        let out_json = Command::new(trout_bin())
            .current_dir(&base)
            .env("HOME", &isolated_home)
            .env_remove("USERPROFILE")
            .env_remove("TROUT_CVC5")
            .env("PATH", "")
            .args(["verify", "--rlimit", "0", "--json", "sample.tr"])
            .output()
            .unwrap();
        assert!(!out_json.status.success());
        let parsed = parse_json(std::str::from_utf8(&out_json.stdout).unwrap()).unwrap();
        assert_eq!(
            json_obj_get(&parsed, "verified").and_then(json_bool),
            Some(false)
        );
        assert!(
            !String::from_utf8_lossy(&out_json.stderr).contains("trout setup cvc5"),
            "JSON mode must not emit text hint"
        );
    }

    // 2. When `TROUT_CVC5` points to an executable cvc5 binary, no setup hint is printed.
    let stub = base.join("cvc5_stub");
    fs::write(&stub, "#!/bin/sh\necho 'This is cvc5 version 1.3.2'\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&stub).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&stub, perms).unwrap();
    }
    let with_cvc5 = Command::new(trout_bin())
        .current_dir(&base)
        .env("TROUT_CVC5", &stub)
        .args(["verify", "--rlimit", "0", "sample.tr"])
        .output()
        .unwrap();
    assert!(!with_cvc5.status.success());
    let with_stderr = String::from_utf8_lossy(&with_cvc5.stderr);
    assert!(
        !with_stderr.contains("trout setup cvc5"),
        "must not print setup hint when cvc5 is discovered:\n{with_stderr}"
    );

    let _ = fs::remove_dir_all(&base);
}
