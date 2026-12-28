//! Phase 1 (`#195`) CI verification for `packages/trout-ui`:
//! 1. Canonical formatting (`trout fmt --check`) across all `trout-ui` sources.
//! 2. Strict verification (`trout verify --strict --json`) with 0 unknowns, 0 refutations,
//!    and 0 `@unverified` / trust-exempt obligations, plus zero `Alloc`/`Mem`/`IO`/`FFI`
//!    effects on the frame step signatures.
//! 3. Native Cranelift and LLVM `--release` execution of all `trout-ui` layout, NeedsText,
//!    HiDPI, invariant, draw-list, and viewport tests.
//! 4. Exact byte-for-byte golden static ANSI box-drawing preview parity across 3 viewports.
//! 5. Freestanding `wasm32-unknown-unknown` core build (`0` imports, `<= 60 KB` gzipped),
//!    ABI v1 handshake, `memory.grow` overflow recovery, and 1,000 / 10,000-node latency budgets.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use trout_core::JsonVal;
use trout_lsp::json_rpc::parse_json;
use trout_syntax::ast::TopItemKind;
use trout_syntax::parse_source;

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

fn json_obj_get<'a>(val: &'a JsonVal, key: &str) -> Option<&'a JsonVal> {
    match val {
        JsonVal::Object(entries) => entries
            .iter()
            .find(|(k, _)| k.as_str() == key)
            .map(|(_, v)| v),
        _ => None,
    }
}

fn json_int(val: &JsonVal) -> Option<i64> {
    match val {
        JsonVal::Int(n) => i64::try_from(*n).ok(),
        _ => None,
    }
}

fn json_bool(val: &JsonVal) -> Option<bool> {
    match val {
        JsonVal::Bool(b) => Some(*b),
        _ => None,
    }
}

fn assert_strict_verified_zero_unknowns(manifest: &Path, min_proven: i64) {
    let out = Command::new(trout_bin())
        .current_dir(repo_root())
        .args(["verify", "--strict", "--json", manifest.to_str().unwrap()])
        .output()
        .expect("run trout verify --strict --json");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "trout verify --strict failed for {}:\nstdout:\n{stdout}\nstderr:\n{stderr}",
        manifest.display()
    );
    let doc = parse_json(&stdout).expect("parse verify JSON");
    assert_eq!(
        json_obj_get(&doc, "verified").and_then(json_bool),
        Some(true),
        "expected verified=true for {}",
        manifest.display()
    );
    let JsonVal::Array(pkgs) = json_obj_get(&doc, "package_counts").unwrap() else {
        panic!("missing package_counts array");
    };
    let mut total_proven = 0i64;
    for pkg in pkgs {
        let proven = json_obj_get(pkg, "proven").and_then(json_int).unwrap_or(0);
        let refuted = json_obj_get(pkg, "refuted").and_then(json_int).unwrap_or(0);
        let unknown = json_obj_get(pkg, "unknown").and_then(json_int).unwrap_or(0);
        let trust_exempt = json_obj_get(pkg, "trust_exempt")
            .and_then(json_int)
            .unwrap_or(0);
        assert_eq!(refuted, 0, "unexpected refuted obligations in {pkg:?}");
        assert_eq!(unknown, 0, "unexpected unknown obligations in {pkg:?}");
        assert_eq!(
            trust_exempt, 0,
            "unexpected trust_exempt / @unverified obligations in {pkg:?}"
        );
        total_proven += proven;
    }
    assert!(
        total_proven >= min_proven,
        "expected at least {min_proven} proven obligations for {}, got {total_proven}",
        manifest.display()
    );
}

use std::sync::Mutex;

static PHASE1_TEST_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn trout_ui_formats_verifies_strictly_with_zero_effects_and_passes_all_tests() {
    let _guard = PHASE1_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = repo_root();
    let ui_dir = root.join("packages/trout-ui");
    let ui_files = [
        ui_dir.join("src/frame.tr"),
        ui_dir.join("src/layout.tr"),
        ui_dir.join("src/draw.tr"),
        ui_dir.join("src/core_step.tr"),
        ui_dir.join("src/view.tr"),
        ui_dir.join("src/ansi.tr"),
        ui_dir.join("src/test_host.tr"),
        ui_dir.join("src/lib.tr"),
        ui_dir.join("examples/preview/src/main.tr"),
    ];

    // 1. Canonical formatting check
    let mut fmt_cmd = Command::new(trout_bin());
    fmt_cmd.current_dir(&root).args(["fmt", "--check"]);
    for f in &ui_files {
        fmt_cmd.arg(f);
    }
    let fmt_out = fmt_cmd.output().expect("run trout fmt --check");
    assert!(
        fmt_out.status.success(),
        "trout fmt --check failed:\n{}",
        String::from_utf8_lossy(&fmt_out.stderr)
    );

    // 2. Zero Alloc/Mem/IO/FFI effects in the frame step signatures
    for (file, fn_name) in [
        (ui_dir.join("src/core_step.tr"), "step_frame"),
        (ui_dir.join("src/layout.tr"), "run_layout"),
        (ui_dir.join("src/draw.tr"), "run_draw"),
    ] {
        let src = fs::read_to_string(&file).expect("read source");
        let ast = parse_source(&src).expect("parse source");
        let found = ast.items.iter().find_map(|item| match &item.kind {
            TopItemKind::Fn(f) if f.sig.name == fn_name => Some(f),
            _ => None,
        });
        let f = found.unwrap_or_else(|| panic!("missing `{fn_name}` in {}", file.display()));
        assert!(
            f.sig.effects.is_empty(),
            "`{fn_name}` must declare zero effects (no Alloc/Mem/IO/FFI), got {:?}",
            f.sig.effects
        );
    }

    // 3. Strict verification with 0 unknowns, 0 refutations, 0 @unverified
    assert_strict_verified_zero_unknowns(&ui_dir.join("trout.toml"), 250);
    assert_strict_verified_zero_unknowns(&ui_dir.join("examples/preview/trout.toml"), 250);

    // 4. Cranelift and LLVM --release test execution
    for (label, extra) in [
        ("cranelift", vec!["--backend", "cranelift"]),
        ("llvm-release", vec!["--release"]),
    ] {
        let mut cmd = Command::new(trout_bin());
        cmd.current_dir(&root).arg("test");
        cmd.args(&extra);
        cmd.arg(ui_dir.join("trout.toml"));
        let out = cmd.output().expect("run trout test");
        assert!(
            out.status.success(),
            "trout test ({label}) failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // 5. Golden static ANSI preview parity at all 3 viewport sizes
    let preview_out = Command::new(trout_bin())
        .current_dir(&root)
        .args(["run", "packages/trout-ui/examples/preview/trout.toml"])
        .output()
        .expect("run ui-preview example");
    assert!(
        preview_out.status.success(),
        "ui-preview run failed:\n{}",
        String::from_utf8_lossy(&preview_out.stderr)
    );
    let actual_ansi = String::from_utf8(preview_out.stdout).expect("UTF-8 stdout");
    let golden_ansi = fs::read_to_string(ui_dir.join("examples/preview/golden_ansi.txt"))
        .expect("read golden_ansi.txt");
    assert_eq!(
        actual_ansi, golden_ansi,
        "static ANSI preview drifted from golden_ansi.txt"
    );
}

#[test]
fn trout_ui_wasm_core_meets_zero_imports_size_and_10k_node_latency_budgets() {
    let _guard = PHASE1_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = repo_root();
    let ui_src = root.join("packages/trout-ui/src");
    let tmp = std::env::temp_dir().join(format!("trout_ui_wasm_p1_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).expect("create temp dir");
    let wasm_out = tmp.join("trout_ui_core.wasm");

    let build = Command::new(trout_bin())
        .current_dir(&root)
        .args([
            "build",
            "--bin",
            "--release",
            "--lto",
            "thin",
            "--target",
            "wasm32-unknown-unknown",
            "-o",
            wasm_out.to_str().unwrap(),
            ui_src.join("frame.tr").to_str().unwrap(),
            ui_src.join("layout.tr").to_str().unwrap(),
            ui_src.join("draw.tr").to_str().unwrap(),
            ui_src.join("core_step.tr").to_str().unwrap(),
        ])
        .output()
        .expect("build trout-ui freestanding wasm");
    assert!(
        build.status.success(),
        "freestanding wasm build failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    let bench = Command::new("node")
        .current_dir(&root)
        .args([
            "benchmarks/ui_core_bench/bench_wasm.mjs",
            wasm_out.to_str().unwrap(),
            "--enforce-budgets",
        ])
        .output()
        .expect("run Node.js Wasm 1k/10k benchmark");
    let stdout = String::from_utf8_lossy(&bench.stdout);
    let stderr = String::from_utf8_lossy(&bench.stderr);
    assert!(
        bench.status.success(),
        "Wasm 1k/10k benchmark failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let doc = parse_json(&stdout).expect("parse benchmark JSON");
    assert_eq!(
        json_obj_get(&doc, "wasm_imports").and_then(json_int),
        Some(0)
    );
    let gz = json_obj_get(&doc, "wasm_gzip_bytes")
        .and_then(json_int)
        .unwrap();
    assert!(gz <= 60 * 1024, "gzipped wasm {gz} exceeds 60 KiB");

    let _ = fs::remove_dir_all(&tmp);
}
