use std::{env::consts::EXE_SUFFIX, path::Path, process::Command};
use trout_llvm::{LtoMode, link_native_executable};

/// Link the same C harness with each backend using the host's object and linker conventions.
pub fn run_pair(
    dir: &Path,
    source: &str,
    cl: &[u8],
    llvm: &[u8],
    lto: LtoMode,
) -> (String, String) {
    (
        run(dir, "cranelift", source, cl, "-O0", LtoMode::None),
        run(dir, "llvm", source, llvm, "-O3", lto),
    )
}

fn run(dir: &Path, name: &str, source: &str, obj: &[u8], opt: &str, lto: LtoMode) -> String {
    let bin = dir.join(format!("{name}{EXE_SUFFIX}"));
    link_native_executable(source, obj, lto, opt, &bin, dir)
        .unwrap_or_else(|e| panic!("link {name}: {e}"));
    let run = Command::new(&bin).output().unwrap();
    assert!(
        run.status.success(),
        "{name} exited with {}: {}",
        run.status,
        String::from_utf8_lossy(&run.stderr)
    );
    let stdout = String::from_utf8(run.stdout).unwrap();
    // These drivers use CRT printf, which writes CRLF in Windows text mode.
    if cfg!(windows) {
        stdout.replace("\r\n", "\n")
    } else {
        stdout
    }
}
