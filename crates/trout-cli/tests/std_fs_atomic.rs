use std::{fs, path::Path, process::Command};
use trout_check::TargetProfile;
use trout_llvm::NativeScratch;
use trout_mir::{interp::run_mir_fn_with_files, lower_to_mir};
use trout_runtime::SimRuntime;

mod wasm_support;

fn project(source: &str) -> NativeScratch {
    let dir = NativeScratch::create().unwrap();
    fs::write(dir.join("main.tr"), source).unwrap();
    fs::write(
        dir.join("trout.toml"),
        "[package]\nname = \"fs_atomic\"\nversion = \"0.1.0\"\nentry = \"main.tr\"\n",
    )
    .unwrap();
    dir
}

#[test]
fn temporary_files_atomic_replacement_and_bounded_walk() {
    let dir = project(include_str!("fixtures/fs_atomic.tr"));
    let resolved = trout_check::resolve_project(&dir).unwrap();
    let files: Vec<_> = resolved
        .files
        .into_iter()
        .map(|(_, _, file)| file)
        .collect();
    let mir = lower_to_mir("fs_atomic", &files, &Default::default()).unwrap();
    let mut sim = SimRuntime::seeded(115);
    let result =
        run_mir_fn_with_files(&mir, "trout_main", &[], 10_000_000, sim.files_mut()).unwrap();
    assert_eq!(result.ret_i64, 0);
    assert_eq!(sim.files_mut().active(), 0);
    let files = sim.files_mut().simulated_files().unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(files[Path::new("/tree/z")], b"lake");

    let mut traces = Vec::new();
    for backend in ["cranelift", "llvm"] {
        let run_dir = NativeScratch::create().unwrap();
        let exe = run_dir.join("client");
        let cli = env!("CARGO_BIN_EXE_trout");
        let mut build = Command::new(cli);
        build
            .current_dir(&*dir)
            .args(["build", "--bin", "--backend", backend]);
        let mut replay = Command::new(cli);
        replay
            .current_dir(&*dir)
            .args(["test", "--trace", "--seed", "115", "--backend", backend]);
        if backend == "llvm" {
            build.arg("--release");
            replay.arg("--release");
        }
        let built = build.arg("-o").arg(&exe).output().unwrap();
        assert!(built.status.success(), "{backend} build: {built:?}");
        let out = Command::new(&exe).current_dir(&*run_dir).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{backend}: {out:?}");
        assert_eq!(fs::read(run_dir.join("tree/z")).unwrap(), b"lake");
        assert_eq!(fs::read(run_dir.join("tree/a/fish")).unwrap(), b"trout");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(run_dir.join("tree/z"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o077,
                0
            );
        }

        let replay = replay.output().unwrap();
        assert!(replay.status.success(), "{backend} replay: {replay:?}");
        assert!(!dir.join("tree").exists());
        let trace: Vec<String> = String::from_utf8(replay.stdout)
            .unwrap()
            .lines()
            .filter(|line| line.trim_start().starts_with("0 "))
            .map(str::to_owned)
            .collect();
        for op in [
            "fs.temp_create",
            "fs.temp_persist",
            "fs.dir_identity",
            "fs.open_dir_bounded",
        ] {
            assert!(
                trace.iter().any(|line| line.contains(op)),
                "{backend}: missing {op}"
            );
        }
        traces.push(trace);
    }
    assert_eq!(traces[0], traces[1]);
}

#[test]
fn temporary_files_cannot_be_forged_or_reused_after_consumption() {
    for bad in [
        "fn bad() -> i64 { let t = fs::TempFile { handle: 3, spelling: \"other\" } 0 }",
        r#"fn bad() -> Result[i64, fs::FsError] ! FS, Rand {
            pool p = StackPool::fixed(100)
            let t = fs::temp_file(mut p, ".", "a")?
            let _ = t.persist("done")?
            let _ = t.discard()
            Ok(0)
        }"#,
    ] {
        let dir = project(&format!("use std::fs\n{bad}"));
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .current_dir(&*dir)
            .arg("check")
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("E0320"),
            "{out:?}"
        );
    }
}

#[test]
#[cfg(unix)]
fn file_lock_contention_scatter_gather_and_scoped_mapping() {
    let dir = project(include_str!("fixtures/mapped_file.tr"));
    let resolved = trout_check::resolve_project(&dir).unwrap();
    let files: Vec<_> = resolved.files.into_iter().map(|(_, _, f)| f).collect();
    let mir = lower_to_mir("mapped_file", &files, &Default::default()).unwrap();
    let mut sim = SimRuntime::seeded(117);
    let result =
        run_mir_fn_with_files(&mir, "trout_main", &[], 2_000_000, sim.files_mut()).unwrap();
    assert_eq!(result.ret_i64, 0);
    assert_eq!(sim.files_mut().active(), 0);
    let cli = env!("CARGO_BIN_EXE_trout");
    let mut traces = Vec::new();
    for backend in ["cranelift", "llvm"] {
        let native = NativeScratch::create().unwrap();
        for action in ["build", "test"] {
            let mut cmd = Command::new(cli);
            cmd.current_dir(&*dir).args([action, "--backend", backend]);
            if backend == "llvm" {
                cmd.arg("--release");
            }
            if action == "build" {
                cmd.args(["--bin", "-o"]).arg(native.join("client"));
            } else {
                cmd.args(["--trace", "--seed", "117"]);
            }
            let out = cmd.output().unwrap();
            assert!(out.status.success(), "{action} {backend}: {out:?}");
            if action == "build" {
                let out = Command::new(native.join("client"))
                    .current_dir(&*native)
                    .output()
                    .unwrap();
                assert_eq!(out.status.code(), Some(0), "{backend}: {out:?}");
            } else {
                let lines: Vec<_> = String::from_utf8(out.stdout)
                    .unwrap()
                    .lines()
                    .filter(|s| s.trim_start().starts_with("0 "))
                    .map(str::to_owned)
                    .collect();
                for event in [
                    "fs.lock",
                    "fs.writev",
                    "fs.readv",
                    "fs.mmap.open",
                    "fs.mmap.close",
                ] {
                    assert!(lines.iter().any(|s| s.contains(event)), "missing {event}");
                }
                traces.push(lines);
            }
        }
    }
    assert_eq!(traces[0], traces[1]);
}

#[test]
fn wasi_file_reports_unsupported_mapping_locks_and_vectors() {
    let target = TargetProfile::WASM32_WASIP1;
    if !wasm_support::available(target) || !wasm_support::runtime_available(target) {
        return;
    }
    let dir = project(
        r#"use std::fs
use std::io
pub fn main() -> i64 ! FS, Mem {
    pool p = StackPool::fixed(64)
    let mut f = match fs::open(mut p, "main.tr") { Ok(v) => v, _ => return 1 }
    match f.try_lock(fs::Shared) { Err(fs::Unsupported) => {}, _ => return 2 }
    match fs::mmap_readonly(mut p, f) { Err(fs::Unsupported) => {}, _ => return 3 }
    let buf = match Bytes::try_alloc(mut p, 1, 0) { Ok(v) => v, _ => return 4 }
    match f.write_vectored2(buf, buf) { Err(e) => if e.kind() == io::Unsupported { 0 } else { 5 }, _ => 6 }
}"#,
    );
    let out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .current_dir(&*dir)
        .args(["run", "--target", target.triple])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
}

#[test]
fn wasm_temporary_files_and_wasi_simulation() {
    let cli = env!("CARGO_BIN_EXE_trout");
    let source = r#"use std::fs
pub fn main() -> i64 ! FS, Rand {
    pool p = StackPool::fixed(512)
    match fs::temp_file(mut p, ".", "try") {
        Err(fs::Unsupported) => 0,
        _ => 1,
    }
}"#;
    for target in [TargetProfile::WASM32_WASIP1, TargetProfile::WASM32_UNKNOWN] {
        if wasm_support::available(target) && wasm_support::runtime_available(target) {
            let dir = project(if target == TargetProfile::WASM32_WASIP1 {
                include_str!("fixtures/fs_atomic.tr")
            } else {
                source
            });
            #[cfg(unix)]
            if target == TargetProfile::WASM32_WASIP1 {
                for (to, link) in [
                    (".", "fixture-back"),
                    ("a", "fixture-alias"),
                    ("missing", "fixture-missing"),
                ] {
                    std::os::unix::fs::symlink(to, dir.join(link)).unwrap();
                }
            }
            let out = Command::new(cli)
                .current_dir(&*dir)
                .args(["run", "--target", target.triple])
                .output()
                .unwrap();
            assert_eq!(out.status.code(), Some(0), "{}: {out:?}", target.triple);
            if target == TargetProfile::WASM32_WASIP1 {
                let replay = project(include_str!("fixtures/fs_atomic.tr"));
                let out = Command::new(cli)
                    .current_dir(&*replay)
                    .args(["test", "--target", target.triple, "--seed", "115"])
                    .output()
                    .unwrap();
                assert!(out.status.success(), "WASI simulation: {out:?}");
            }
        }
    }
}
