use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use trout_check::TargetProfile;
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
fn async_effect_polymorphism_runs_deterministically_on_both_backends_and_tracks_frames() {
    let root = repo_root();
    let example = root.join("examples/runnable/async_effect_poly.tr");

    // 1. Format check & static check pass cleanly
    let fmt = Command::new(trout_bin())
        .args(["fmt", "--check"])
        .arg(&example)
        .output()
        .expect("run trout fmt --check");
    assert!(
        fmt.status.success(),
        "async_effect_poly.tr is not formatted:\n{}",
        String::from_utf8_lossy(&fmt.stderr)
    );

    let chk = Command::new(trout_bin())
        .args(["check", "--json"])
        .arg(&example)
        .output()
        .expect("run trout check");
    assert!(
        chk.status.success(),
        "trout check failed:\n{}{}",
        String::from_utf8_lossy(&chk.stdout),
        String::from_utf8_lossy(&chk.stderr)
    );

    // 2. Query layout verifies specialized `[!Async]` FutureFrames exist and pure fns do not
    let layout = Command::new(trout_bin())
        .args(["query", "layout", "--json"])
        .arg(&example)
        .output()
        .expect("run trout query layout");
    assert!(layout.status.success());
    let parsed_layout = parse_json(std::str::from_utf8(&layout.stdout).unwrap()).unwrap();
    let JsonVal::Object(frames) = json_obj_get(&parsed_layout, "async_frames").unwrap() else {
        panic!("expected async_frames object");
    };
    assert!(
        frames.contains_key("apply_twice[!Async]"),
        "expected apply_twice[!Async] frame: {:?}",
        frames.keys().collect::<Vec<_>>()
    );
    assert!(
        frames.contains_key("retry_once[!Async]"),
        "expected retry_once[!Async] frame: {:?}",
        frames.keys().collect::<Vec<_>>()
    );
    assert!(frames.contains_key("wait_then_apply"));
    assert!(frames.contains_key("async_effect_polymorphic_combinators_and_scope"));
    assert!(!frames.contains_key("pure_effect_polymorphic_combinators"));
    assert!(!frames.contains_key("double_sync"));

    // 3. Run `@test` + `@sim_test` on BOTH Cranelift and LLVM O3 and assert identical seeded traces
    let mut traces = Vec::new();
    for backend in ["cranelift", "llvm"] {
        let out = Command::new(trout_bin())
            .args([
                "test",
                "--json",
                "--trace",
                "--backend",
                backend,
                "--seed",
                "77",
            ])
            .arg(&example)
            .output()
            .expect("run trout test");
        assert!(
            out.status.success(),
            "trout test ({backend}) failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed = parse_json(std::str::from_utf8(&out.stdout).unwrap()).unwrap();
        let JsonVal::Array(tests) = json_obj_get(&parsed, "tests").unwrap() else {
            panic!("expected tests array");
        };
        assert_eq!(tests.len(), 2);
        let sim_trace = tests
            .iter()
            .find(|t| {
                json_str(json_obj_get(t, "name").unwrap())
                    == Some("async_effect_polymorphic_combinators_and_scope")
            })
            .unwrap();
        let trace_json = json_obj_get(sim_trace, "trace").unwrap().to_pretty_string();
        let (_, after_cancel) = trace_json
            .split_once("async.cancel")
            .expect("expected async.cancel event in polymorphic scope trace");
        assert!(
            after_cancel.find("async.ack").unwrap() < after_cancel.find("async.reclaim").unwrap(),
            "cancellation must ack before reclaim in polymorphic async scope:\n{trace_json}"
        );
        traces.push(trace_json);
    }
    assert_eq!(
        traces[0], traces[1],
        "Cranelift and LLVM O3 simulator traces must be bit-identical"
    );

    // 4. Native `trout run` prints pure combinator output cleanly
    let run = Command::new(trout_bin())
        .args(["run", "--release"])
        .arg(&example)
        .output()
        .expect("run trout run --release");
    assert!(
        run.status.success(),
        "trout run failed:\n{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert!(
        stdout.contains("91"),
        "expected 19+48+6+8+10=91, got {stdout}"
    );
    assert!(stdout.contains("trout-v0.3-poly-ok"), "got {stdout}");
}

#[test]
fn setup_sysroot_doctor_and_cross_os_link_pipeline_invoke_target_linker_with_foreign_objects() {
    let tmp = std::env::temp_dir().join(format!("trout_phase18_cross_link_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    let foreign = if TargetProfile::host().unwrap() == TargetProfile::MACOS_ARM64 {
        TargetProfile::LINUX_X64
    } else {
        TargetProfile::MACOS_ARM64
    };

    // 1. Create a realistic sysroot bundle directory and install it via `trout setup sysroot`
    let bundle_dir = tmp.join("bundle");
    fs::create_dir_all(bundle_dir.join("lib")).unwrap();
    fs::create_dir_all(bundle_dir.join("sysroot/usr/lib/x86_64-linux-gnu")).unwrap();
    fs::create_dir_all(bundle_dir.join("sysroot/usr/lib/gcc/x86_64-linux-gnu/13")).unwrap();
    fs::write(bundle_dir.join("lib/libtrout_rt.a"), b"!<arch>\n").unwrap();
    fs::write(bundle_dir.join("link-libs.txt"), "-lpthread -lm -ldl -lc\n").unwrap();

    let trout_home = tmp.join("trout_home");
    let setup = Command::new(trout_bin())
        .env("TROUT_HOME", &trout_home)
        .args([
            "setup",
            "sysroot",
            foreign.triple,
            "--bundle",
            bundle_dir.to_str().unwrap(),
            "--json",
        ])
        .output()
        .expect("run trout setup sysroot");
    assert!(
        setup.status.success(),
        "trout setup sysroot failed:\n{}{}",
        String::from_utf8_lossy(&setup.stdout),
        String::from_utf8_lossy(&setup.stderr)
    );
    let setup_json = parse_json(std::str::from_utf8(&setup.stdout).unwrap()).unwrap();
    assert_eq!(
        json_bool(json_obj_get(&setup_json, "ok").unwrap()),
        Some(true)
    );
    assert_eq!(
        json_str(json_obj_get(&setup_json, "target").unwrap()),
        Some(foreign.triple)
    );

    // 2. Verify `trout doctor --json` discovers the installed sysroot under `TROUT_HOME`
    let doc = Command::new(trout_bin())
        .env("TROUT_HOME", &trout_home)
        .args(["doctor", "--json"])
        .output()
        .expect("run trout doctor");
    assert!(doc.status.success());
    let doc_json = parse_json(std::str::from_utf8(&doc.stdout).unwrap()).unwrap();
    let cross_obj = json_obj_get(&doc_json, "cross_linking").unwrap();
    let JsonVal::Array(sysroots) = json_obj_get(cross_obj, "sysroots").unwrap() else {
        panic!("expected sysroots array in doctor output");
    };
    assert!(
        sysroots.iter().any(|s| {
            json_str(json_obj_get(s, "target").unwrap()) == Some(foreign.triple)
                && json_bool(json_obj_get(s, "has_runtime").unwrap()) == Some(true)
                && json_bool(json_obj_get(s, "has_sysroot").unwrap()) == Some(true)
        }),
        "expected installed sysroot {} in doctor output: {doc_json:?}",
        foreign.triple
    );

    // 3. Use a native stub on every host. Windows cannot run a shebang linker.
    let args_log = tmp.join("linker_args.txt");
    let obj_magic_log = tmp.join("obj_magics.txt");
    let name = if foreign == TargetProfile::MACOS_ARM64 {
        "ld64.lld"
    } else {
        "ld.lld"
    };
    let mock_ld = tmp.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    let mock_src = tmp.join("mock_linker.rs");
    fs::write(&mock_src, r#"
use std::{env, fs, io::Write, path::Path};

fn main() {
    let args: Vec<_> = env::args().skip(1).collect();
    let exe = env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    fs::write(dir.join("linker_args.txt"), args.join("\n")).unwrap();
    let mut magics = fs::File::create(dir.join("obj_magics.txt")).unwrap();
    for arg in &args {
        if arg.ends_with(".o") && Path::new(arg).is_file() {
            let obj = fs::read(arg).unwrap();
            writeln!(magics, "{arg} {:08x}", u32::from_be_bytes(obj[..4].try_into().unwrap())).unwrap();
        }
    }
    let output = args.windows(2).find(|pair| pair[0] == "-o").unwrap();
    fs::write(&output[1], "MOCK_CROSS_BIN\n").unwrap();
}
"#).unwrap();
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let compiled = Command::new(rustc)
        .arg("--edition=2024")
        .arg(&mock_src)
        .arg("-o")
        .arg(&mock_ld)
        .output()
        .unwrap();
    assert!(
        compiled.status.success(),
        "mock linker compilation: {compiled:?}"
    );

    let src = tmp.join("hello.tr");
    fs::write(&src, "fn main() -> i64 { 42 }\n").unwrap();
    let out_bin = tmp.join("cross_out_bin");

    // Auto-discovers installed sysroot from TROUT_HOME while using explicit `--linker`!
    let build = Command::new(trout_bin())
        // Cargo exports the CLI build script's host archive to integration
        // tests. Cross-linking must discover the installed target archive.
        .env_remove("TROUT_RUNTIME_ARCHIVE")
        .env("TROUT_HOME", &trout_home)
        .args([
            "build",
            "--bin",
            "--release",
            "--target",
            foreign.triple,
            "--linker",
            mock_ld.to_str().unwrap(),
            "-o",
            out_bin.to_str().unwrap(),
            src.to_str().unwrap(),
        ])
        .output()
        .expect("run cross trout build --bin");
    assert!(
        build.status.success(),
        "cross trout build --bin failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    assert!(out_bin.is_file());

    let logged_args = fs::read_to_string(&args_log).unwrap();
    let logged_magics = fs::read_to_string(&obj_magic_log).unwrap();
    let installed = trout_home
        .join("sysroots")
        .join(foreign.triple)
        .join("lib/libtrout_rt.a");
    assert!(
        logged_args.lines().any(|arg| Path::new(arg) == installed),
        "expected installed target runtime archive in linker arguments:\n{logged_args}"
    );
    if foreign == TargetProfile::LINUX_X64 {
        assert!(
            logged_args.contains("--sysroot="),
            "expected --sysroot passed to ld.lld:\n{logged_args}"
        );
        assert!(
            logged_args.contains("-lpthread"),
            "expected link-libs passed to ld.lld:\n{logged_args}"
        );
        // Both compiled entry.o and trout.o MUST have ELF magic `7f454c46`!
        let elf_count = logged_magics
            .lines()
            .filter(|l| l.ends_with("7f454c46"))
            .count();
        assert!(
            elf_count >= 2,
            "expected both entry.o and trout.o to be ELF objects:\n{logged_magics}"
        );
    } else {
        let macho_count = logged_magics
            .lines()
            .filter(|l| l.ends_with("cffaedfe"))
            .count();
        assert!(
            macho_count >= 2,
            "expected both entry.o and trout.o to be Mach-O 64-bit objects:\n{logged_magics}"
        );
    }

    // 4. Missing sysroot fails cleanly before emission
    let missing = Command::new(trout_bin())
        .env("TROUT_HOME", tmp.join("empty_home"))
        .env_remove("TROUT_SYSROOT")
        .args([
            "build",
            "--bin",
            "--target",
            foreign.triple,
            "-o",
            tmp.join("never_created").to_str().unwrap(),
            src.to_str().unwrap(),
        ])
        .output()
        .expect("run cross build without sysroot");
    assert!(!missing.status.success());
    let err_msg = String::from_utf8_lossy(&missing.stderr);
    assert!(
        err_msg.contains("link") && err_msg.contains("--sysroot"),
        "expected actionable cross-link error, got: {err_msg}"
    );
    assert!(!Path::new(&tmp.join("never_created")).exists());

    let _ = fs::remove_dir_all(&tmp);
}
