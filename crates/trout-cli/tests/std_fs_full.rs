mod wasm_support;

use std::{fs, process::Command};
use trout_check::TargetProfile;
use trout_core::JsonVal;
use trout_llvm::emit_llvm_ir_for_target;
use trout_lsp::json_rpc::parse_json;
use trout_mir::{interp::run_mir_fn_with_files, lower_to_mir};
use trout_runtime::SimRuntime;

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "trout_std_fs_full_{tag}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

const FULL_FS_EXERCISE: &str = r#"use std::fs
use std::io

fn exercise_fs_full(windows_host: bool) -> i64 ! FS {
    pool p = StackPool::fixed(8192)
    match fs::create_dir_all("tree/nested") {
        Ok(true) => {},
        _ => return 1,
    }

    // 1. OpenOptions: O_RDWR | O_CREAT | O_EXCL
    let excl = fs::OpenOptions {
        read: true,
        write: true,
        append: false,
        create: false,
        create_new: true,
        truncate: false,
    }
    let mut f = match fs::open_with(mut p, "tree/nested/record.bin", excl) {
        Ok(file) => file,
        Err(_) => return 2,
    }
    // Second O_EXCL open must fail with AlreadyExists.
    let dup_ok = match fs::open_with(mut p, "tree/nested/record.bin", excl) {
        Err(e) => match e {
            fs::AlreadyExists => e.kind() == io::ErrorKind::AlreadyExists,
            _ => false,
        },
        Ok(f2) => {
            let _ = f2.close()
            false
        },
    }
    if !dup_ok {
        return 3
    }
    // Invalid empty OpenOptions must fail with InvalidInput.
    let bad_opts = fs::open_options()
    let bad_ok = match fs::open_with(mut p, "tree/nested/record.bin", bad_opts) {
        Err(fs::InvalidInput) => true,
        _ => false,
    }
    if !bad_ok {
        return 4
    }

    // 2. Sequential write + tell + pread/pwrite preserving cursor
    let initial = match Bytes::from_str(mut p, "0123456789") {
        Ok(b) => b,
        Err(_) => return 5,
    }
    if fs::write(mut f, initial) != 10 {
        return 6
    }
    match f.tell() {
        Ok(10) => {},
        _ => return 7,
    }
    // Seek to offset 3 so we can verify read_at / write_at keep cursor at 3.
    match fs::seek(mut f, io::SeekFrom::Start(3)) {
        Ok(3) => {},
        _ => return 8,
    }
    let patch = match Bytes::from_str(mut p, "AB") {
        Ok(b) => b,
        Err(_) => return 9,
    }
    match f.write_at(6, patch) {
        Ok(2) => {},
        _ => return 10,
    }
    let mut at_buf = match Bytes::try_alloc(mut p, 4, 0) {
        Ok(b) => b,
        Err(_) => return 11,
    }
    match f.read_at(5, mut at_buf) {
        Ok(4) => {},
        _ => return 12,
    }
    // Expected bytes at 5..9: "5AB8" -> [53, 65, 66, 56]
    if core::octet(at_buf, 0) != 53
        || core::octet(at_buf, 1) != 65
        || core::octet(at_buf, 2) != 66
        || core::octet(at_buf, 3) != 56
    {
        return 13
    }
    // Cursor must still be at 3!
    match f.tell() {
        Ok(3) => {},
        _ => return 14,
    }
    // Sequential read from cursor 3 should read "345A".
    let mut seq_buf = match Bytes::try_alloc(mut p, 4, 0) {
        Ok(b) => b,
        Err(_) => return 15,
    }
    if fs::read(mut f, mut seq_buf) != 4 {
        return 16
    }
    if core::octet(seq_buf, 0) != 51 || core::octet(seq_buf, 3) != 65 {
        return 17
    }

    // 3. sync_all, sync_data, set_len (shrink then zero-extend), File::metadata
    match f.sync_all() {
        Ok(true) => {},
        _ => return 18,
    }
    match f.sync_data() {
        Ok(true) => {},
        _ => return 19,
    }
    match f.set_len(8) {
        Ok(true) => {},
        _ => return 20,
    }
    match f.metadata() {
        Ok(m) => {
            if m.len != 8 || m.file_type != fs::FileType::RegularFile || m.readonly {
                return 21
            }
            if (m.mode == (0 as u32)) != windows_host {
                return 22
            }
        },
        Err(_) => return 23,
    }
    match f.set_len(12) {
        Ok(true) => {},
        _ => return 24,
    }
    let mut ext_buf = match Bytes::try_alloc(mut p, 4, 99) {
        Ok(b) => b,
        Err(_) => return 25,
    }
    match f.read_at(8, mut ext_buf) {
        Ok(4) => {},
        _ => return 26,
    }
    // Zero-extended bytes must be 0.
    if core::octet(ext_buf, 0) != 0 || core::octet(ext_buf, 3) != 0 {
        return 27
    }
    if !f.close() {
        return 28
    }

    // 4. Symlinks, hard links, metadata vs symlink_metadata, read_link, canonicalize, copy_file
    match fs::symlink("nested/record.bin", "tree/rec.link") {
        Ok(true) => {},
        _ => return 29,
    }
    if !fs::is_symlink("tree/rec.link") || fs::is_symlink("tree/nested/record.bin") {
        return 30
    }
    match fs::symlink_metadata("tree/rec.link") {
        Ok(m) => if m.file_type != fs::FileType::Symlink { return 31 },
        Err(_) => return 32,
    }
    match fs::metadata("tree/rec.link") {
        Ok(m) => if m.file_type != fs::FileType::RegularFile || m.len != 12 { return 33 },
        Err(_) => return 34,
    }
    match fs::metadata("tree/nested") {
        Ok(m) => if m.file_type != fs::FileType::Directory { return 35 },
        Err(_) => return 36,
    }
    match fs::read_link(mut p, "tree/rec.link", 128) {
        Ok(t) => if t != "nested/record.bin" && !(windows_host && t == "nested\\record.bin") { return 37 },
        Err(_) => return 38,
    }
    match fs::canonicalize(mut p, "tree/./rec.link", 512) {
        Ok(c) => if c.len < 16 { return 39 },
        Err(_) => return 40,
    }
    match fs::hard_link("tree/nested/record.bin", "tree/rec.hard") {
        Ok(true) => {},
        _ => return 41,
    }
    // Modify original via read+write OpenOptions and observe the update through the hard link.
    let rw = fs::OpenOptions {
        read: true,
        write: true,
        append: false,
        create: false,
        create_new: false,
        truncate: false,
    }
    let mut orig = match fs::open_with(mut p, "tree/nested/record.bin", rw) {
        Ok(file) => file,
        Err(_) => return 42,
    }
    let mark = match Bytes::from_str(mut p, "ZZ") {
        Ok(b) => b,
        Err(_) => return 43,
    }
    match orig.write_at(0, mark) {
        Ok(2) => {},
        _ => return 44,
    }
    if !orig.close() {
        return 45
    }
    let mut hard_f = match fs::open(mut p, "tree/rec.hard") {
        Ok(file) => file,
        Err(_) => return 46,
    }
    let mut hard_head = match Bytes::try_alloc(mut p, 2, 0) {
        Ok(b) => b,
        Err(_) => return 47,
    }
    match hard_f.read_at(0, mut hard_head) {
        Ok(2) => {},
        _ => return 48,
    }
    if !hard_f.close() {
        return 49
    }
    if core::octet(hard_head, 0) != 90 || core::octet(hard_head, 1) != 90 {
        return 50
    }

    match fs::copy_file("tree/nested/record.bin", "tree/rec.copy") {
        Ok(12) => {},
        _ => return 51,
    }

    // 5. Streaming Dir iteration in per-entry inner pools + explicit close_dir
    let mut d = match fs::open_dir(mut p, "tree") {
        Ok(dir) => dir,
        Err(_) => return 52,
    }
    let mut count = 0
    let mut saw_dir = false
    let mut saw_link = false
    let mut saw_hard = false
    let mut saw_copy = false
    while true {
        pool ep = StackPool::fixed(256)
        match d.next_entry(mut ep, 64) {
            Ok(Some(entry)) => {
                count += 1
                if entry.name == "nested" && entry.file_type == fs::FileType::Directory {
                    saw_dir = true
                } else if entry.name == "rec.link" && entry.file_type == fs::FileType::Symlink {
                    saw_link = true
                } else if entry.name == "rec.hard" && entry.file_type == fs::FileType::RegularFile {
                    saw_hard = true
                } else if entry.name == "rec.copy" && entry.file_type == fs::FileType::RegularFile {
                    saw_copy = true
                }
            },
            Ok(None) => break,
            Err(_) => return 53,
        }
    }
    if !fs::close_dir(move d) {
        return 54
    }
    if count != 4 || !saw_dir || !saw_link || !saw_hard || !saw_copy {
        return 55
    }

    // 6. Pool-exit automatic cleanup of an unclosed linear Dir handle
    {
        pool scoped = StackPool::fixed(128)
        let _leaked_until_scope_exit = match fs::open_dir(mut scoped, "tree/nested") {
            Ok(dir) => dir,
            Err(_) => return 56,
        }
    }

    // 7. Recursive remove_dir_all
    match fs::remove_dir_all("tree") {
        Ok(true) => {},
        _ => return 57,
    }
    if fs::path_exists("tree") {
        return 58
    }
    0
}
"#;

#[test]
fn open_options_random_access_sync_metadata_symlinks_copy_and_streaming_dir_host_sim_and_mir() {
    let dir = temp_dir("full_parity");
    let main_src = dir.join("main.tr");
    fs::write(
        &main_src,
        format!("{FULL_FS_EXERCISE}\nfn main() -> i64 ! FS {{ exercise_fs_full(false) }}\n"),
    )
    .unwrap();
    fs::write(
        dir.join("trout.toml"),
        "[package]\nname = \"fs_full\"\nentry = \"main.tr\"\n",
    )
    .unwrap();

    // 1. MIR interpreter with SimRuntime virtual FS.
    let project = trout_check::resolve_project(&dir).unwrap();
    let files: Vec<_> = project.files.into_iter().map(|(_, _, file)| file).collect();
    let mir = lower_to_mir("fs_full", &files, &Default::default()).unwrap();
    let mut sim = SimRuntime::seeded(109);
    let mir_res =
        run_mir_fn_with_files(&mir, "trout_main", &[], 10_000_000, sim.files_mut()).unwrap();
    assert_eq!(mir_res.ret_i64, 0, "MIR returned {}", mir_res.ret_i64);
    assert_eq!(sim.files_mut().active(), 0);
    assert!(sim.files_mut().simulated_files().unwrap().is_empty());

    // The Windows host reports zero POSIX mode bits. The virtual FS above
    // and replay below use simulated Unix permissions on all hosts.
    #[cfg(windows)]
    fs::write(
        &main_src,
        format!("{FULL_FS_EXERCISE}\nfn main() -> i64 ! FS {{ exercise_fs_full(true) }}\n"),
    )
    .unwrap();
    // 2. Native host OS binaries (Cranelift and LLVM --release).
    let cli = env!("CARGO_BIN_EXE_trout");
    for backend in ["cranelift", "llvm"] {
        let sandbox = dir.join(backend);
        fs::create_dir_all(&sandbox).unwrap();
        let exe = sandbox
            .join("fs_full_bin")
            .with_extension(std::env::consts::EXE_EXTENSION);
        let mut cmd = Command::new(cli);
        cmd.args(["build", "--bin", "--backend", backend]);
        if backend == "llvm" {
            cmd.arg("--release");
        }
        let build = cmd.arg("-o").arg(&exe).arg(&main_src).output().unwrap();
        assert!(
            build.status.success(),
            "{backend} build failed:\n{}",
            String::from_utf8_lossy(&build.stderr)
        );
        let run = Command::new(&exe).current_dir(&sandbox).output().unwrap();
        assert_eq!(run.status.code(), Some(0), "{backend}: {run:?}");
        assert!(!sandbox.join("tree").exists());
    }

    // 3. Deterministic @sim_test across Cranelift and LLVM --release with identical replay traces.
    let sim_src = dir.join("sim.tr");
    fs::write(
        &sim_src,
        format!(
            "{FULL_FS_EXERCISE}\n@sim_test\nfn fs_full_sim() ! FS {{ assert_eq(exercise_fs_full(false), 0) }}\n"
        ),
    )
    .unwrap();
    let mut traces = Vec::new();
    for backend in ["cranelift", "llvm"] {
        let mut cmd = Command::new(cli);
        cmd.args([
            "test",
            "--json",
            "--trace",
            "--seed",
            "109",
            "--backend",
            backend,
        ]);
        if backend == "llvm" {
            cmd.arg("--release");
        }
        let out = cmd.arg(&sim_src).output().unwrap();
        assert!(
            out.status.success(),
            "{backend} sim_test failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let JsonVal::Object(report) =
            parse_json(std::str::from_utf8(&out.stdout).unwrap()).unwrap()
        else {
            panic!("expected JSON object report");
        };
        let JsonVal::Array(tests) = &report["tests"] else {
            panic!("missing tests array");
        };
        let [JsonVal::Object(test)] = tests.as_slice() else {
            panic!("expected 1 test result: {tests:?}");
        };
        assert_eq!(test["deterministic"], JsonVal::Bool(true));
        let JsonVal::Array(trace) = &test["trace"] else {
            panic!("missing trace");
        };
        for expected_op in [
            "fs.open_with",
            "fs.write_at",
            "fs.read_at",
            "fs.sync_all",
            "fs.sync_data",
            "fs.set_len",
            "fs.file_metadata",
            "fs.symlink",
            "fs.read_link",
            "fs.canonicalize",
            "fs.hard_link",
            "fs.copy",
            "fs.open_dir",
            "fs.dir_next",
            "fs.close_dir",
            "fs.remove_dir_all",
        ] {
            assert!(
                trace
                    .iter()
                    .any(|e| matches!(e, JsonVal::Str(s) if s.contains(expected_op))),
                "{backend}: missing `{expected_op}` in trace"
            );
        }
        traces.push(trace.clone());
    }
    assert_eq!(traces[0], traces[1], "Cranelift and LLVM traces diverged");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn dir_linear_handle_safety_and_fs_effect_enforcement() {
    let dir = temp_dir("dir_safety");
    let cli = env!("CARGO_BIN_EXE_trout");

    // 1. Use-after-move of Dir after close_dir must fail with E0320.
    let uam = dir.join("dir_uam.tr");
    fs::write(
        &uam,
        r#"use std::fs
fn bad() -> i64 ! FS {
    pool p = StackPool::fixed(512)
    let mut d = match fs::open_dir(mut p, ".") {
        Ok(x) => x,
        Err(_) => return 1,
    }
    let _ = fs::close_dir(move d)
    let _ = d.next_entry(mut p, 32)
    0
}
"#,
    )
    .unwrap();
    let out = Command::new(cli)
        .args(["check"])
        .arg(&uam)
        .output()
        .unwrap();
    assert!(!out.status.success(), "expected Dir use-after-move to fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("E0320"),
        "expected E0320 for Dir use-after-move, got: {stderr}"
    );

    // 2. Forging fs::Dir struct literal outside std::fs must fail with E0320.
    let forge = dir.join("dir_forge.tr");
    fs::write(
        &forge,
        r#"use std::fs
fn bad() -> i64 ! FS {
    let d = fs::Dir { handle: 1 }
    let _ = fs::close_dir(move d)
    0
}
"#,
    )
    .unwrap();
    let out = Command::new(cli)
        .args(["check"])
        .arg(&forge)
        .output()
        .unwrap();
    assert!(!out.status.success(), "expected Dir forgery to fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("E0320"),
        "expected E0320 for Dir forgery, got: {stderr}"
    );

    // 3. Calling new FS functions without ! FS must fail with E0316.
    let missing_fs = dir.join("missing_fs.tr");
    fs::write(
        &missing_fs,
        r#"use std::fs
fn bad() -> i64 {
    let _ = fs::metadata("foo")
    0
}
"#,
    )
    .unwrap();
    let out = Command::new(cli)
        .args(["check"])
        .arg(&missing_fs)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "expected fs::metadata without ! FS to fail"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("E0316") && stderr.contains("! FS"),
        "expected E0316 ! FS error, got: {stderr}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn wasi_preview1_llvm_ir_and_optional_live_execution() {
    let dir = temp_dir("wasi_fs");
    let src = dir.join("main.tr");
    fs::write(
        &src,
        format!(
            "{FULL_FS_EXERCISE}\n@sim_test\nfn wasi_fs_sim() ! FS {{ assert_eq(exercise_fs_full(false), 0) }}\nfn main() -> i64 ! FS {{ exercise_fs_full(false) }}\n"
        ),
    )
    .unwrap();
    fs::write(
        dir.join("trout.toml"),
        "[package]\nname = \"wasi_fs\"\nentry = \"main.tr\"\n",
    )
    .unwrap();

    let project = trout_check::resolve_project(&dir).unwrap();
    let files: Vec<_> = project.files.into_iter().map(|(_, _, file)| file).collect();
    let mir = lower_to_mir("wasi_fs", &files, &Default::default()).unwrap();
    let ir = emit_llvm_ir_for_target(&mir, TargetProfile::WASM32_WASIP1);
    assert!(
        ir.contains("target triple = \"wasm32-wasip1\""),
        "missing wasm32-wasip1 target triple"
    );
    assert!(ir.contains("trout_rt_fs_input"));
    assert!(ir.contains("trout_rt_fs_output"));
    assert!(ir.contains("trout_rt_release_files"));

    // Run live WASI @sim_test when wasm32-wasip1 toolchain and wasmtime are available (e.g. CI).
    if wasm_support::available(TargetProfile::WASM32_WASIP1)
        && wasm_support::runtime_available(TargetProfile::WASM32_WASIP1)
    {
        let cli = env!("CARGO_BIN_EXE_trout");
        let test_out = Command::new(cli)
            .args(["test", "--target", "wasm32-wasip1"])
            .arg(&src)
            .output()
            .unwrap();
        assert!(
            test_out.status.success(),
            "wasm32-wasip1 sim_test failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&test_out.stdout),
            String::from_utf8_lossy(&test_out.stderr)
        );
    }

    let _ = fs::remove_dir_all(&dir);
}
