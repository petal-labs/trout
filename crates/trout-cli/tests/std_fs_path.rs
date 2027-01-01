use std::{fs, path::Path, process::Command};
use trout_mir::{interp::run_mir_fn_with_files, lower_to_mir};
use trout_runtime::SimRuntime;

const FILE_OPERATIONS: &str = r#"use std::fs
use std::path
use std::str as text
fn equal(a: Str, b: Str) -> bool { a.len == b.len && text::starts_with(a, b) }
fn exercise() -> i64 ! FS {
    pool p = StackPool::fixed(8192)
    pool tiny = StackPool::fixed(1)
    let dir = match path::normalize(mut p, "tree/ignored/.././sub//") { Ok(v) => v, Err(_) => return 1 }
    if !equal(dir, "tree/sub") || fs::path_exists(dir) { return 2 }
    if !match fs::create_dir_all(dir) { Ok(v) => v, Err(_) => false } { return 3 }
    if !fs::is_dir(dir) || fs::is_file(dir) { return 4 }
    let first = match path::join(mut p, dir, "a\nb") { Ok(s) => s, Err(_) => return 5 }
    if !equal(fs::basename(first), "a\nb") || !equal(fs::parent(first), dir) { return 6 }
    let last = match path::join(mut p, dir, "魚.txt") { Ok(s) => s, Err(_) => return 7 }
    if !equal(path::stem(last), "魚") { return 8 }
    if !match path::ext(last) { Some(e) => equal(e, "txt"), None => false } { return 9 }
    if !match fs::write_str_file(mut p, last, "é") { Ok(n) => n == 2, Err(_) => false } { return 10 }
    if !match fs::write_str_file(mut p, first, "first") { Ok(n) => n == 5, Err(_) => false } { return 11 }
    if !match fs::create_dir("tree/sub/z") { Ok(v) => v, Err(_) => false } { return 12 }
    // Names plus their NUL delimiters occupy exactly 14 bytes.
    if !match fs::read_dir(mut p, dir, 13) { Err(fs::ReadFailed) => true, _ => false } { return 13 }
    let listing = match fs::read_dir(mut p, dir, 14) { Ok(v) => v, Err(_) => return 14 }
    if listing.len != 3 { return 15 }
    if !equal(listing[0], "a\nb") || !equal(listing[1], "z") || !equal(listing[2], "魚.txt") { return 16 }
    if !match fs::read_dir(mut tiny, dir, 14) { Err(fs::FsPoolFull) => true, _ => false } { return 17 }
    if !match fs::remove_dir(dir) { Err(_) => true, Ok(_) => false } { return 18 }
    if !match fs::rename(last, "tree/result") { Ok(v) => v, Err(_) => false } { return 19 }
    if fs::path_exists(last) || !fs::is_file("tree/result") { return 20 }
    let more = match Bytes::from_str(mut p, "🐟") { Ok(b) => b, Err(_) => return 21 }
    if !match fs::append_file(mut p, "tree/result", more) { Ok(n) => n == 4, Err(_) => false } { return 22 }
    let got = match fs::read_to_str(mut p, "tree/result") { Ok(s) => s, Err(_) => return 23 }
    if !equal(got, "é🐟") { return 24 }
    let invalid = match Bytes::try_alloc(mut p, 1, 255) { Ok(b) => b, Err(_) => return 25 }
    if !match fs::write_file(mut p, first, invalid) { Ok(n) => n == 1, Err(_) => false } { return 26 }
    if !match fs::read_to_str(mut p, first) { Err(fs::InvalidData) => true, _ => false } { return 27 }
    if !match fs::remove_file(first) { Ok(v) => v, Err(_) => false } { return 28 }
    if !match fs::remove_dir("tree/sub/z") { Ok(v) => v, Err(_) => false } { return 29 }
    if !match fs::remove_dir(dir) { Ok(v) => v, Err(_) => false } { return 30 }
    0
}"#;

#[test]
fn directory_operations_and_utf8_match_host_and_replay() {
    let dir = std::env::temp_dir().join(format!("trout_std_fs_path_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let source = dir.join("main.tr");
    fs::write(
        &source,
        format!("{FILE_OPERATIONS}\nfn main() -> i64 ! FS {{ exercise() }}"),
    )
    .unwrap();
    fs::write(
        dir.join("trout.toml"),
        "[package]\nname = \"fs_client\"\nentry = \"main.tr\"\n",
    )
    .unwrap();
    let project = trout_check::resolve_project(&dir).unwrap();
    let files: Vec<_> = project.files.into_iter().map(|(_, _, file)| file).collect();
    let mir = lower_to_mir("fs_client", &files, &Default::default()).unwrap();
    for _ in 0..2 {
        let mut sim = SimRuntime::seeded(73);
        let result =
            run_mir_fn_with_files(&mir, "trout_main", &[], 5_000_000, sim.files_mut()).unwrap();
        assert_eq!(result.ret_i64, 0);
        assert_eq!(sim.files_mut().active(), 0);
        let snapshot = sim.files_mut().simulated_files().unwrap();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[Path::new("/tree/result")], "é🐟".as_bytes());
    }
    let simfile = dir.join("replay.tr");
    fs::write(
        &simfile,
        format!("{FILE_OPERATIONS}\n@sim_test\nfn fs_replay() -> i64 ! FS {{ exercise() }}"),
    )
    .unwrap();
    // Win32 disallows control characters in filenames. Keep the byte budget
    // and ordering identical, and exercise newlines in the virtual filesystem.
    #[cfg(windows)]
    fs::write(
        &source,
        format!("{FILE_OPERATIONS}\nfn main() -> i64 ! FS {{ exercise() }}")
            .replace(r"a\nb", "a b"),
    )
    .unwrap();
    let mut traces = Vec::new();
    for backend in ["cranelift", "llvm"] {
        let sandbox = dir.join(backend);
        fs::create_dir_all(&sandbox).unwrap();
        let exe = sandbox
            .join("client")
            .with_extension(std::env::consts::EXE_EXTENSION);
        let cli = env!("CARGO_BIN_EXE_trout");
        let build = Command::new(cli)
            .args(["build", "--bin", "--backend", backend, "-o"])
            .arg(&exe)
            .arg(&source)
            .output()
            .unwrap();
        assert!(
            build.status.success(),
            "{backend}: {}",
            String::from_utf8_lossy(&build.stderr)
        );
        let run = Command::new(exe).current_dir(&sandbox).output().unwrap();
        assert_eq!(run.status.code(), Some(0), "{backend}: {run:?}");
        assert_eq!(
            fs::read(sandbox.join("tree/result")).unwrap(),
            "é🐟".as_bytes()
        );
        assert!(!sandbox.join("tree/sub").exists());
        let replay = Command::new(cli)
            .current_dir(&dir)
            .args(["test", "--backend", backend, "--seed", "73", "--trace"])
            .arg(&simfile)
            .output()
            .unwrap();
        assert!(replay.status.success(), "{backend} replay: {replay:?}");
        assert!(!dir.join("tree").exists());
        let lines: Vec<_> = String::from_utf8(replay.stdout)
            .unwrap()
            .lines()
            .map(str::trim_start)
            .filter(|line| {
                line.split_once(' ').is_some_and(|(time, event)| {
                    time.parse::<u64>().is_ok() && event.starts_with("fs.")
                })
            })
            .map(str::to_owned)
            .collect();
        for op in ["fs.read_dir", "fs.rename", "fs.close"] {
            assert!(
                lines.iter().any(|line| line
                    .split_once(' ')
                    .is_some_and(|(_, event)| event.starts_with(op))),
                "{backend}: {lines:?}"
            );
        }
        traces.push(lines);
    }
    assert_eq!(traces[0], traces[1]);
    fs::remove_dir_all(dir).unwrap();
}
