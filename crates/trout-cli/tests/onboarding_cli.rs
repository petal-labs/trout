use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use trout_core::JsonVal;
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
    if !verified_fully {
        // Every user symbol must prove cleanly; only `std__net__valid_count` may be `unknown`.
        assert_eq!(
            non_proven,
            vec![("std__net__valid_count".to_string(), "unknown".to_string())],
            "only std__net__valid_count may be unknown"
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
fn trout_verify_never_prints_a_cvc5_hint_on_unknown() {
    let base = fresh_temp_dir("solver_hint");
    let sample = base.join("sample.tr");
    fs::write(
        &sample,
        "pub fn clamp(x: i64, lo: i64, hi: i64) -> i64\n  req lo <= hi\n  ens ret >= lo && ret <= hi\n{\n    if x < lo {\n        lo\n    } else if x > hi {\n        hi\n    } else {\n        x\n    }\n}\n",
    )
    .unwrap();
    let isolated_home = base.join("empty_home");
    fs::create_dir_all(&isolated_home).unwrap();
    for json in [false, true] {
        let mut args = vec!["verify", "--rlimit", "0", "sample.tr"];
        if json {
            args.insert(1, "--json");
        }
        let out = Command::new(trout_bin())
            .current_dir(&base)
            .env("HOME", &isolated_home)
            .env_remove("USERPROFILE")
            .env("PATH", "")
            .args(&args)
            .output()
            .unwrap();
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.contains("cvc5"), "{stderr}");
        if json {
            let parsed = parse_json(std::str::from_utf8(&out.stdout).unwrap()).unwrap();
            assert_eq!(
                json_obj_get(&parsed, "verified").and_then(json_bool),
                Some(false)
            );
        } else {
            assert!(
                String::from_utf8_lossy(&out.stdout).contains("clamp -> unknown"),
                "{}",
                String::from_utf8_lossy(&out.stdout)
            );
        }
    }

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn trout_describe_index_errors_flag_order_and_escaping() {
    let dir_a = fresh_temp_dir("describe_a");
    let dir_b = fresh_temp_dir("describe_b");

    // Bare index (text and JSON) succeed and repeat byte-for-byte across unrelated directories.
    let txt_a = run_in(&dir_a, &["describe"]);
    let txt_b = run_in(&dir_b, &["describe"]);
    assert!(txt_a.status.success());
    assert!(txt_a.stderr.is_empty());
    assert_eq!(txt_a.stdout, txt_b.stdout);
    let txt_out = String::from_utf8_lossy(&txt_a.stdout);
    assert!(txt_out.contains("TOPICS:"), "{txt_out}");

    let json_a = run_in(&dir_a, &["describe", "--json"]);
    let json_b = run_in(&dir_b, &["describe", "--json"]);
    assert!(json_a.status.success());
    assert!(json_a.stderr.is_empty());
    assert_eq!(json_a.stdout, json_b.stdout);

    let parsed = parse_json(std::str::from_utf8(&json_a.stdout).unwrap()).unwrap();
    assert_eq!(
        json_obj_get(&parsed, "schema_version"),
        Some(&JsonVal::Int(1))
    );
    assert!(
        json_obj_get(&parsed, "toolchain")
            .and_then(json_str)
            .is_some_and(|s| s.starts_with("trout "))
    );
    assert_eq!(
        json_obj_get(&parsed, "kind").and_then(json_str),
        Some("index")
    );
    assert_eq!(json_obj_get(&parsed, "topic"), Some(&JsonVal::Null));
    assert_eq!(json_obj_get(&parsed, "selector"), Some(&JsonVal::Null));
    let results = json_obj_get(&parsed, "results").unwrap();
    assert!(matches!(
        json_obj_get(results, "topics"),
        Some(JsonVal::Array(_))
    ));

    // Help flags succeed in both text and JSON modes regardless of flag order.
    let help_txt = run_in(&dir_a, &["describe", "--help"]);
    assert!(help_txt.status.success());
    assert!(String::from_utf8_lossy(&help_txt.stdout).contains("USAGE:"));

    let help_json_1 = run_in(&dir_a, &["describe", "--help", "--json"]);
    let help_json_2 = run_in(&dir_a, &["describe", "--json", "-h"]);
    assert!(help_json_1.status.success());
    assert!(help_json_1.stderr.is_empty());
    assert_eq!(help_json_1.stdout, help_json_2.stdout);
    assert_eq!(help_json_1.stdout, json_a.stdout);

    // Invalid flag fails cleanly and honors `--json` regardless of flag order.
    let bad_flag_1 = run_in(&dir_a, &["describe", "--nope", "--json"]);
    let bad_flag_2 = run_in(&dir_a, &["describe", "--json", "--nope"]);
    assert!(!bad_flag_1.status.success());
    assert!(bad_flag_1.stderr.is_empty());
    assert_eq!(bad_flag_1.stdout, bad_flag_2.stdout);
    let parsed_flag = parse_json(std::str::from_utf8(&bad_flag_1.stdout).unwrap()).unwrap();
    let err_flag = json_obj_get(&parsed_flag, "error").unwrap();
    assert_eq!(
        json_obj_get(err_flag, "code").and_then(json_str),
        Some("unknown_flag")
    );

    // Unknown topic with special characters escapes cleanly in JSON and fails non-zero.
    let tricky = "no\"such\\topic\tname";
    let unk_json = run_in(&dir_a, &["describe", tricky, "--json"]);
    assert!(!unk_json.status.success());
    assert!(unk_json.stderr.is_empty());
    let parsed_unk = parse_json(std::str::from_utf8(&unk_json.stdout).unwrap()).unwrap();
    let err_unk = json_obj_get(&parsed_unk, "error").unwrap();
    assert_eq!(
        json_obj_get(err_unk, "code").and_then(json_str),
        Some("unknown_topic")
    );
    assert_eq!(
        json_obj_get(err_unk, "topic").and_then(json_str),
        Some(tricky)
    );

    let unk_txt = run_in(&dir_a, &["describe", "nonexistent"]);
    assert!(!unk_txt.status.success());
    assert!(unk_txt.stdout.is_empty());
    assert!(String::from_utf8_lossy(&unk_txt.stderr).contains("unknown describe topic"));

    // Extra arguments fail with `unexpected_argument`.
    let extra = run_in(&dir_a, &["describe", "a", "b", "c", "--json"]);
    assert!(!extra.status.success());
    assert!(extra.stderr.is_empty());
    let parsed_extra = parse_json(std::str::from_utf8(&extra.stdout).unwrap()).unwrap();
    let err_extra = json_obj_get(&parsed_extra, "error").unwrap();
    assert_eq!(
        json_obj_get(err_extra, "code").and_then(json_str),
        Some("unexpected_argument")
    );

    let _ = fs::remove_dir_all(&dir_a);
    let _ = fs::remove_dir_all(&dir_b);
}

#[test]
fn trout_describe_works_as_isolated_binary_without_manifest_std_or_tools() {
    let base = fresh_temp_dir("describe_isolated");
    let bin_dir = base.join("trout テスト bin");
    let work_parent = base.join("parent テスト manifest");
    let work_child = work_parent.join("empty leaf dir");
    let empty_home = base.join("empty home");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::create_dir_all(&work_child).unwrap();
    fs::create_dir_all(&empty_home).unwrap();

    // Place a malformed `trout.toml` in the parent directory to ensure no manifest discovery runs.
    fs::write(work_parent.join("trout.toml"), "[[[ malformed toml !!!\n").unwrap();

    let exe_name = if cfg!(windows) { "trout.exe" } else { "trout" };
    let isolated_bin = bin_dir.join(exe_name);
    fs::copy(trout_bin(), &isolated_bin).unwrap();

    // Compare output of the isolated binary against the original binary with no PATH/std/tools.
    for args in [
        &["describe", "--json"][..],
        &["describe", "builtins", "--json"][..],
        &["describe", "features", "--json"][..],
        &["describe", "syntax", "--json"][..],
        &["describe", "types", "--json"][..],
        &["describe", "diagnostics", "--json"][..],
    ] {
        let expected_json = run_in(&base, args);
        assert!(expected_json.status.success());

        let mut cmd = Command::new(&isolated_bin);
        cmd.current_dir(&work_child)
            .env("HOME", &empty_home)
            .env("TROUT_HOME", base.join("missing_trout_home"))
            .env("TROUT_CACHE_DIR", base.join("missing_cache"))
            .env("TROUT_STD_PATH", base.join("missing_std"))
            .env("TROUT_RT_ARCHIVE", base.join("missing_rt.a"))
            .env_remove("USERPROFILE")
            .env_remove("TROUT_CC")
            .env_remove("TROUT_LINKER")
            .env("PATH", "")
            .args(args);
        let isolated_json = cmd.output().unwrap();
        assert!(
            isolated_json.status.success(),
            "isolated {args:?} failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&isolated_json.stdout),
            String::from_utf8_lossy(&isolated_json.stderr)
        );
        assert!(isolated_json.stderr.is_empty());
        assert_eq!(isolated_json.stdout, expected_json.stdout);
    }

    // Verify no files or cache directories were written inside `work_child` or `empty_home`.
    assert_eq!(fs::read_dir(&work_child).unwrap().count(), 0);
    assert_eq!(fs::read_dir(&empty_home).unwrap().count(), 0);
    assert!(!base.join("missing_trout_home").exists());
    assert!(!base.join("missing_cache").exists());

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn trout_describe_features_reports_targets_statuses_and_ignores_env_and_manifests() {
    let empty_dir = fresh_temp_dir("describe_features_empty");
    let proj_dir = fresh_temp_dir("describe_features_proj");
    fs::write(
        proj_dir.join("trout.toml"),
        "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n\n\
         [capabilities]\nallow_effects = [\"Process\", \"Net\", \"FS\"]\n\n\
         [trust]\nffi = [\"probe\"]\n",
    )
    .unwrap();

    // Index topic list and features advertised_topics must agree.
    let idx_out = run_in(&empty_dir, &["describe", "--json"]);
    assert!(idx_out.status.success());
    let idx_json = parse_json(std::str::from_utf8(&idx_out.stdout).unwrap()).unwrap();
    let idx_results = json_obj_get(&idx_json, "results").unwrap();
    let JsonVal::Array(idx_topics) = json_obj_get(idx_results, "topics").unwrap() else {
        panic!("expected topics array");
    };
    let idx_ids: Vec<&str> = idx_topics
        .iter()
        .filter_map(|t| json_obj_get(t, "id").and_then(json_str))
        .collect();
    assert!(idx_ids.contains(&"features"));

    // Environment & manifest invariance: missing tools/PATH vs populated project + env overrides.
    let clean_feat = Command::new(trout_bin())
        .current_dir(&empty_dir)
        .env("PATH", "")
        .env("TROUT_HOME", &empty_dir)
        .env_remove("TROUT_SYSROOT")
        .env_remove("TROUT_RT_ARCHIVE")
        .args(["describe", "features", "--json"])
        .output()
        .unwrap();
    assert!(clean_feat.status.success());
    assert!(clean_feat.stderr.is_empty());

    let dirty_feat = Command::new(trout_bin())
        .current_dir(&proj_dir)
        .env("TROUT_SYSROOT", "/nonexistent/sysroot")
        .env("TROUT_RT_ARCHIVE", "/nonexistent/libtrout_rt.a")
        .env("TROUT_WASM_RUNNER", "/nonexistent/runner")
        .args(["describe", "--json", "features"])
        .output()
        .unwrap();
    assert!(dirty_feat.status.success());
    assert!(dirty_feat.stderr.is_empty());
    assert_eq!(
        clean_feat.stdout, dirty_feat.stdout,
        "describe features --json must not depend on PATH, sysroots, env vars, or trout.toml"
    );

    let feat_doc = parse_json(std::str::from_utf8(&clean_feat.stdout).unwrap()).unwrap();
    let results = json_obj_get(&feat_doc, "results").unwrap();
    let JsonVal::Array(advertised) = json_obj_get(results, "advertised_topics").unwrap() else {
        panic!("expected advertised_topics array");
    };
    let adv_ids: Vec<&str> = advertised.iter().filter_map(json_str).collect();
    assert_eq!(idx_ids, adv_ids);

    // Compiler identity is separate from language specs.
    let compiler = json_obj_get(results, "compiler").unwrap();
    assert!(
        json_obj_get(compiler, "kernel_version")
            .and_then(json_str)
            .is_some()
    );
    assert!(matches!(
        json_obj_get(results, "language_specs"),
        Some(JsonVal::Array(specs)) if specs.len() >= 3
    ));
    assert!(matches!(
        json_obj_get(results, "targets"),
        Some(JsonVal::Array(targets)) if targets.len() == 6
    ));

    // Check supported, restricted, unsupported, alias, target, and unknown lookups.
    for (selector, expected_id, expected_status) in [
        ("contracts", "contracts", "supported"),
        ("scoped-threads", "scoped-threads", "restricted"),
        ("wasm", "webassembly", "restricted"),
        ("tailrec", "tailrec", "unsupported"),
    ] {
        let out = run_in(&empty_dir, &["describe", "features", selector, "--json"]);
        assert!(out.status.success(), "lookup {selector} failed");
        assert!(out.stderr.is_empty());
        let doc = parse_json(std::str::from_utf8(&out.stdout).unwrap()).unwrap();
        assert_eq!(
            json_obj_get(&doc, "selector").and_then(json_str),
            Some(expected_id)
        );
        let f_obj = json_obj_get(json_obj_get(&doc, "results").unwrap(), "feature").unwrap();
        assert_eq!(
            json_obj_get(f_obj, "status").and_then(json_str),
            Some(expected_status)
        );
    }

    // Target lookup via recognized triple.
    let win = run_in(
        &empty_dir,
        &["describe", "features", "x86_64-pc-windows-msvc", "--json"],
    );
    assert!(win.status.success());
    let win_doc = parse_json(std::str::from_utf8(&win.stdout).unwrap()).unwrap();
    let t_obj = json_obj_get(json_obj_get(&win_doc, "results").unwrap(), "target").unwrap();
    assert_eq!(
        json_obj_get(t_obj, "binary_linking").and_then(json_str),
        Some("native_host_only")
    );
    assert_eq!(json_obj_get(t_obj, "c_long_bytes"), Some(&JsonVal::Int(4)));

    // Unknown feature fails with `unknown_item`.
    let unknown = run_in(
        &empty_dir,
        &["describe", "features", "no_such_feat", "--json"],
    );
    assert!(!unknown.status.success());
    assert!(unknown.stderr.is_empty());
    let unk_doc = parse_json(std::str::from_utf8(&unknown.stdout).unwrap()).unwrap();
    let err = json_obj_get(&unk_doc, "error").unwrap();
    assert_eq!(
        json_obj_get(err, "code").and_then(json_str),
        Some("unknown_item")
    );

    // Existing `trout doctor --json` remains intact.
    let doctor = run_in(&empty_dir, &["doctor", "--json"]);
    assert!(doctor.status.success());
    assert!(parse_json(std::str::from_utf8(&doctor.stdout).unwrap()).is_ok());

    let _ = fs::remove_dir_all(&empty_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn trout_describe_syntax_exposes_keywords_precedence_and_ambiguous_minus() {
    let dir = fresh_temp_dir("describe_syntax");

    // Full syntax list in JSON and text repeats deterministically.
    let list_1 = run_in(&dir, &["describe", "syntax", "--json"]);
    let list_2 = run_in(&dir, &["describe", "--json", "syntax"]);
    assert!(list_1.status.success());
    assert!(list_1.stderr.is_empty());
    assert_eq!(list_1.stdout, list_2.stdout);

    let doc = parse_json(std::str::from_utf8(&list_1.stdout).unwrap()).unwrap();
    let results = json_obj_get(&doc, "results").unwrap();
    assert!(matches!(
        json_obj_get(results, "keywords"),
        Some(JsonVal::Array(kws)) if kws.len() == 40
    ));
    assert!(matches!(
        json_obj_get(results, "constructs"),
        Some(JsonVal::Array(cs)) if cs.len() >= 13
    ));
    assert!(matches!(
        json_obj_get(results, "operators"),
        Some(JsonVal::Array(ops)) if ops.len() >= 30
    ));

    // Lookups for construct, keyword, contextual form, and operator spellings (including `-%`, `-?`).
    for (selector, expected_kind, expected_id) in [
        ("match", "construct", "match"),
        ("contracts", "construct", "contracts"),
        ("while", "keyword", "while"),
        ("@stack", "contextual_form", "ctx.stack_pool"),
        ("+%", "operator", "op.add_wrap"),
        ("-%", "operator", "op.sub_wrap"),
        ("-?", "operator", "op.sub_chk"),
        ("*|", "operator", "op.mul_sat"),
        ("<<", "operator", "op.shl"),
        ("..", "operator", "op.range"),
        ("as", "operator", "op.cast"),
        ("op.neg", "operator", "op.neg"),
        ("op.sub", "operator", "op.sub"),
    ] {
        let out = run_in(&dir, &["describe", "syntax", selector, "--json"]);
        assert!(
            out.status.success(),
            "syntax lookup `{selector}` failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stderr.is_empty());
        let d = parse_json(std::str::from_utf8(&out.stdout).unwrap()).unwrap();
        assert_eq!(
            json_obj_get(&d, "selector").and_then(json_str),
            Some(expected_id)
        );
        let r = json_obj_get(&d, "results").unwrap();
        assert_eq!(
            json_obj_get(r, "entry_kind").and_then(json_str),
            Some(expected_kind)
        );
    }

    // Ambiguous `-` fails deterministically with `ambiguous_alias` both with and without `--`.
    let amb_1 = run_in(&dir, &["describe", "syntax", "-", "--json"]);
    let amb_2 = run_in(&dir, &["describe", "--json", "syntax", "--", "-"]);
    assert!(!amb_1.status.success());
    assert!(amb_1.stderr.is_empty());
    assert_eq!(amb_1.stdout, amb_2.stdout);
    let amb_doc = parse_json(std::str::from_utf8(&amb_1.stdout).unwrap()).unwrap();
    let amb_err = json_obj_get(&amb_doc, "error").unwrap();
    assert_eq!(
        json_obj_get(amb_err, "code").and_then(json_str),
        Some("ambiguous_alias")
    );
    assert_eq!(
        json_obj_get(amb_err, "candidates"),
        Some(&JsonVal::Array(vec![
            JsonVal::Str("op.neg".into()),
            JsonVal::Str("op.sub".into()),
        ]))
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn trout_describe_types_reports_layouts_128bit_bounds_and_spec_only_types() {
    let dir = fresh_temp_dir("describe_types");

    let list_1 = run_in(&dir, &["describe", "types", "--json"]);
    let list_2 = run_in(&dir, &["describe", "--json", "types"]);
    assert!(list_1.status.success());
    assert!(list_1.stderr.is_empty());
    assert_eq!(list_1.stdout, list_2.stdout);

    let doc = parse_json(std::str::from_utf8(&list_1.stdout).unwrap()).unwrap();
    let results = json_obj_get(&doc, "results").unwrap();
    assert_eq!(
        json_obj_get(results, "pool_slice_overhead_bytes"),
        Some(&JsonVal::Int(16))
    );
    assert!(matches!(
        json_obj_get(results, "target_word_comparison"),
        Some(JsonVal::Array(rows)) if rows.len() == 6
    ));
    assert!(matches!(
        json_obj_get(results, "types"),
        Some(JsonVal::Array(ts)) if ts.len() >= 30
    ));

    // Check fixed-size, zero-size, abstract, and unknown layouts cleanly.
    for (selector, expected_kind, expected_size) in [
        ("i64", "fixed", Some(8i128)),
        ("usize", "fixed", Some(8)),
        ("unit", "fixed", Some(0)),
        ("Str", "fixed", Some(16)),
        ("StackPool", "fixed", Some(32)),
        ("int", "abstract", None),
        ("real", "abstract", None),
        ("isize", "unknown", None),
        ("Option", "parameter_dependent", None),
    ] {
        let out = run_in(&dir, &["describe", "types", selector, "--json"]);
        assert!(out.status.success(), "describe types {selector} failed");
        assert!(out.stderr.is_empty());
        let d = parse_json(std::str::from_utf8(&out.stdout).unwrap()).unwrap();
        let ty = json_obj_get(json_obj_get(&d, "results").unwrap(), "type").unwrap();
        let layout = json_obj_get(ty, "layout").unwrap();
        assert_eq!(
            json_obj_get(layout, "kind").and_then(json_str),
            Some(expected_kind),
            "layout kind mismatch for {selector}"
        );
        match expected_size {
            Some(sz) => assert_eq!(json_obj_get(layout, "size_bytes"), Some(&JsonVal::Int(sz))),
            None => assert_eq!(json_obj_get(layout, "size_bytes"), Some(&JsonVal::Null)),
        }
    }

    // Exact 128-bit decimal bounds encoded as strings.
    let i128_out = run_in(&dir, &["describe", "types", "i128", "--json"]);
    assert!(i128_out.status.success());
    let i128_doc = parse_json(std::str::from_utf8(&i128_out.stdout).unwrap()).unwrap();
    let range = json_obj_get(
        json_obj_get(json_obj_get(&i128_doc, "results").unwrap(), "type").unwrap(),
        "numeric_range",
    )
    .unwrap();
    assert_eq!(
        json_obj_get(range, "min").and_then(json_str),
        Some("-170141183460469231731687303715884105728")
    );
    assert_eq!(
        json_obj_get(range, "max").and_then(json_str),
        Some("170141183460469231731687303715884105727")
    );

    // Unknown type fails cleanly with `unknown_item`.
    let unk = run_in(&dir, &["describe", "types", "NoSuchType", "--json"]);
    assert!(!unk.status.success());
    assert!(unk.stderr.is_empty());
    let unk_doc = parse_json(std::str::from_utf8(&unk.stdout).unwrap()).unwrap();
    let err = json_obj_get(&unk_doc, "error").unwrap();
    assert_eq!(
        json_obj_get(err, "code").and_then(json_str),
        Some("unknown_item")
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn trout_describe_diagnostics_catalogs_codes_variants_and_round_trips_real_emissions() {
    let dir = fresh_temp_dir("describe_diagnostics");

    let list_1 = run_in(&dir, &["describe", "diagnostics", "--json"]);
    let list_2 = run_in(&dir, &["describe", "--json", "diagnostics"]);
    assert!(list_1.status.success());
    assert!(list_1.stderr.is_empty());
    assert_eq!(list_1.stdout, list_2.stdout);

    let doc = parse_json(std::str::from_utf8(&list_1.stdout).unwrap()).unwrap();
    let results = json_obj_get(&doc, "results").unwrap();
    assert!(matches!(
        json_obj_get(results, "diagnostics"),
        Some(JsonVal::Array(ds)) if ds.len() == 97
    ));
    assert!(matches!(
        json_obj_get(results, "retired_exclusions"),
        Some(JsonVal::Array(rs)) if rs.len() == 3
    ));

    // Exact code lookups across checker, verifier, lock, runtime, and registry families.
    for code in [
        "E0001", "E0109", "E0305", "E0316", "E0321", "E0412", "E0514", "L0101", "Q0401", "Q0402",
        "V0104",
    ] {
        let out = run_in(&dir, &["describe", "diagnostics", code, "--json"]);
        assert!(out.status.success(), "describe diagnostics {code} failed");
        assert!(out.stderr.is_empty());
        let d = parse_json(std::str::from_utf8(&out.stdout).unwrap()).unwrap();
        assert_eq!(json_obj_get(&d, "selector").and_then(json_str), Some(code));
    }

    // Feed a real failing `trout check --json` diagnostic code directly into `trout describe diagnostics`.
    let bad_pool = dir.join("shared_pool.tr");
    fs::write(
        &bad_pool,
        "fn work(mut p: @stack) -> Result[i64, PoolFull] ! Async, Alloc(p) { Ok(1) }\n\
         pub fn bad(mut tasks: TaskPool, mut p: @stack) -> Result[(i64, i64), PoolFull] ! Async, Alloc(p) {\n\
             async scope(mut tasks) |s| {\n\
                 let a = s.spawn(work(mut p))\n\
                 let b = s.spawn(work(mut p))\n\
                 s.try_join(a, b).await\n\
             }\n\
         }\n",
    )
    .unwrap();
    let chk = run_in(&dir, &["check", "--json", "shared_pool.tr"]);
    assert!(!chk.status.success());
    let chk_doc = parse_json(std::str::from_utf8(&chk.stdout).unwrap()).unwrap();
    let JsonVal::Array(diags) = chk_doc else {
        panic!("expected check diagnostic array");
    };
    let emitted_code = diags
        .iter()
        .filter_map(|d| json_obj_get(d, "code").and_then(json_str))
        .find(|c| *c == "E0305")
        .expect("expected real E0305 from check --json");
    let desc_305 = run_in(&dir, &["describe", "diagnostics", emitted_code, "--json"]);
    assert!(desc_305.status.success());

    // Feed a real proven `V0104` obligation from `trout verify --json` into `trout describe diagnostics`.
    let ok_contract = dir.join("ok_contract.tr");
    fs::write(
        &ok_contract,
        "pub fn dec_one(x: i64) -> i64\n  req x >= 1\n  ens ret >= 0\n{\n    x - 1\n}\n",
    )
    .unwrap();
    let ver = run_in(&dir, &["verify", "--json", "ok_contract.tr"]);
    assert!(ver.status.success());
    let ver_doc = parse_json(std::str::from_utf8(&ver.stdout).unwrap()).unwrap();
    let JsonVal::Array(reports) = json_obj_get(&ver_doc, "reports").unwrap() else {
        panic!("expected verify reports");
    };
    let JsonVal::Array(obs) = json_obj_get(&reports[0], "obligations").unwrap() else {
        panic!("expected obligations");
    };
    let ob_code = json_obj_get(&obs[0], "code").and_then(json_str).unwrap();
    assert_eq!(ob_code, "V0104");
    let desc_v104 = run_in(&dir, &["describe", "diagnostics", ob_code, "--json"]);
    assert!(desc_v104.status.success());
    let v104_doc = parse_json(std::str::from_utf8(&desc_v104.stdout).unwrap()).unwrap();
    let diag_obj = json_obj_get(json_obj_get(&v104_doc, "results").unwrap(), "diagnostic").unwrap();
    assert_eq!(
        json_obj_get(diag_obj, "default_severity").and_then(json_str),
        Some("conditional")
    );

    // Retired and unknown codes fail cleanly with `unknown_item`.
    for missing in ["E0178", "V0105", "V0106", "E9999", "bogus"] {
        let out = run_in(&dir, &["describe", "diagnostics", missing, "--json"]);
        assert!(!out.status.success(), "expected {missing} to fail lookup");
        assert!(out.stderr.is_empty());
        let d = parse_json(std::str::from_utf8(&out.stdout).unwrap()).unwrap();
        let err = json_obj_get(&d, "error").unwrap();
        assert_eq!(
            json_obj_get(err, "code").and_then(json_str),
            Some("unknown_item")
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn trout_describe_builtins_catalogs_intrinsics_overloads_and_cross_backend_parity() {
    let dir = fresh_temp_dir("describe_builtins");

    // Topic list (text + JSON) agrees on public builtins and excludes private ABI names.
    let list_txt = run_in(&dir, &["describe", "builtins"]);
    assert!(list_txt.status.success());
    assert!(list_txt.stderr.is_empty());
    let txt_str = String::from_utf8_lossy(&list_txt.stdout);
    assert!(
        txt_str.contains("PUBLIC BUILTINS & INTRINSICS"),
        "{txt_str}"
    );
    assert!(txt_str.contains("rotate_left"), "{txt_str}");
    assert!(txt_str.contains("core::rotate_left"), "{txt_str}");
    assert!(!txt_str.contains("trout_rt_"), "{txt_str}");

    let list_json = run_in(&dir, &["describe", "builtins", "--json"]);
    assert!(list_json.status.success());
    assert!(list_json.stderr.is_empty());
    let list_str = std::str::from_utf8(&list_json.stdout).unwrap();
    assert!(!list_str.contains("trout_rt_"));
    assert!(!list_str.contains("__trout_"));
    let parsed = parse_json(list_str).unwrap();
    let results = json_obj_get(&parsed, "results").unwrap();
    let JsonVal::Array(builtins) = json_obj_get(results, "builtins").unwrap() else {
        panic!("expected builtins array");
    };
    assert!(builtins.len() >= 25);

    // Method & qualified lookups agree identically for all 6 bit intrinsics.
    for name in [
        "leading_zeros",
        "trailing_zeros",
        "count_ones",
        "swap_bytes",
        "rotate_left",
        "rotate_right",
    ] {
        let a = run_in(&dir, &["describe", "builtins", name, "--json"]);
        let b = run_in(
            &dir,
            &["describe", "builtins", &format!("core::{name}"), "--json"],
        );
        assert!(a.status.success(), "{name} lookup failed");
        assert!(b.status.success(), "core::{name} lookup failed");
        assert_eq!(a.stdout, b.stdout);
    }

    // Ambiguous aliases fail deterministically with sorted candidates.
    let ambig = run_in(&dir, &["describe", "builtins", "len", "--json"]);
    assert!(!ambig.status.success());
    assert!(ambig.stderr.is_empty());
    let ambig_doc = parse_json(std::str::from_utf8(&ambig.stdout).unwrap()).unwrap();
    let err = json_obj_get(&ambig_doc, "error").unwrap();
    assert_eq!(
        json_obj_get(err, "code").and_then(json_str),
        Some("ambiguous_alias")
    );
    let JsonVal::Array(cands) = json_obj_get(err, "candidates").unwrap() else {
        panic!("expected candidates");
    };
    let cand_strs: Vec<&str> = cands.iter().filter_map(json_str).collect();
    assert_eq!(cand_strs, vec!["Bytes::len", "Str::len"]);

    // Private/internal runtime ops must fail cleanly with `unknown_item`.
    for hidden in [
        "core::fs_open",
        "core::net_connect",
        "trout_rt_input",
        "print_i64",
    ] {
        let out = run_in(&dir, &["describe", "builtins", hidden, "--json"]);
        assert!(!out.status.success(), "expected {hidden} to fail lookup");
        assert!(out.stderr.is_empty());
        let d = parse_json(std::str::from_utf8(&out.stdout).unwrap()).unwrap();
        let e = json_obj_get(&d, "error").unwrap();
        assert_eq!(
            json_obj_get(e, "code").and_then(json_str),
            Some("unknown_item")
        );
    }

    // Cross-backend parity: run all 6 bit intrinsics in both spellings on Cranelift and LLVM.
    let prog = dir.join("bit_parity.tr");
    fs::write(
        &prog,
        "pub fn main() -> i64 ! IO {\n\
             let x: u32 = 0x12345678 as u32\n\
             let a1: i64 = x.leading_zeros()\n\
             let a2: i64 = core::leading_zeros(x)\n\
             let b1: i64 = x.trailing_zeros()\n\
             let b2: i64 = core::trailing_zeros(x)\n\
             let c1: i64 = x.count_ones()\n\
             let c2: i64 = core::count_ones(x)\n\
             let d1: u32 = x.swap_bytes()\n\
             let d2: u32 = core::swap_bytes(x)\n\
             let e1: u32 = x.rotate_left(13)\n\
             let e2: u32 = core::rotate_left(x, 13)\n\
             let f1: u32 = x.rotate_right(7)\n\
             let f2: u32 = core::rotate_right(x, 7)\n\
             assert_eq(a1, a2)\n\
             assert_eq(b1, b2)\n\
             assert_eq(c1, c2)\n\
             assert_eq(d1, d2)\n\
             assert_eq(e1, e2)\n\
             assert_eq(f1, f2)\n\
             let w: u128 = 0x0102030405060708 as u128\n\
             let wc: i64 = w.count_ones()\n\
             assert_eq(wc, core::count_ones(w))\n\
             let wr: u128 = w.rotate_left(16)\n\
             assert_eq(wr, core::rotate_left(w, 16))\n\
             let total: i64 = a1 + b1 + c1 + wc + (d1 as i64) + (e1 as i64) + (f1 as i64)\n\
             println(total)\n\
             0\n\
         }\n",
    )
    .unwrap();
    let cl = run_in(&dir, &["run", "--backend", "cranelift", "bit_parity.tr"]);
    assert!(
        cl.status.success(),
        "cranelift failed: {}",
        String::from_utf8_lossy(&cl.stderr)
    );
    let ll = run_in(
        &dir,
        &["run", "--backend", "llvm", "--release", "bit_parity.tr"],
    );
    assert!(
        ll.status.success(),
        "llvm failed: {}",
        String::from_utf8_lossy(&ll.stderr)
    );
    assert_eq!(cl.stdout, ll.stdout);
    assert!(!cl.stdout.is_empty());

    let _ = fs::remove_dir_all(&dir);
}
