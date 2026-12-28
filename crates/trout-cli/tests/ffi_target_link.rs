//! `[ffi.<name>.<triple>]`: a pinned prebuilt archive and system libraries are linked
//! into native runs, and a hash mismatch stops the build before the linker runs.

use std::path::Path;
use std::process::Command;
use trout_check::TargetProfile;

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn build_archive(dir: &Path) -> Vec<u8> {
    write(
        &dir.join("add.c"),
        "long long c_add_ten(long long x) { return x + 10; }\n",
    );
    let obj = dir.join("add.o");
    let cc = Command::new("clang")
        .args(["-c", "-O1"])
        .arg(dir.join("add.c"))
        .arg("-o")
        .arg(&obj)
        .status()
        .unwrap();
    assert!(cc.success());
    let ar = Command::new("ar")
        .arg("rcs")
        .arg(dir.join("libadd.a"))
        .arg(&obj)
        .status()
        .unwrap();
    assert!(ar.success());
    std::fs::read(dir.join("libadd.a")).unwrap()
}

fn project(dir: &Path, sha: &str, triple: &str) {
    write(
        &dir.join("trout.toml"),
        &format!(
            "[package]\nname = \"t\"\nentry = \"src/main.tr\"\n\
             [trust]\nmodules = [\"src/main.tr\"]\n\
             [ffi.add]\nlib = \"add\"\nkind = \"static\"\n\
             [ffi.add.{triple}]\narchive = \"libadd.a\"\nsha256 = \"{sha}\"\nlibs = [\"m\"]\n"
        ),
    );
    write(
        &dir.join("src/main.tr"),
        "trusted extern \"C\" {\n    fn c_add_ten(x: i64) -> i64 ! FFI\n}\n\
         fn main() -> i64 ! FFI { c_add_ten(32) }\n",
    );
}

fn run(dir: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["run", "--manifest"])
        .arg(dir.join("trout.toml"))
        .output()
        .unwrap()
}

#[test]
fn pinned_target_archive_links_and_tampering_is_rejected() {
    let triple = TargetProfile::host().unwrap().triple;
    let dir = std::env::temp_dir().join(format!("trout_ffi_target_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let sha = trout_core::sha256_hex(&build_archive(&dir));

    project(&dir, &sha, triple);
    let ok = run(&dir);
    assert_eq!(
        ok.status.code(),
        Some(42),
        "stderr: {}",
        String::from_utf8_lossy(&ok.stderr)
    );

    project(&dir, &"0".repeat(64), triple);
    let bad = run(&dir);
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("sha256 mismatch"));

    // A table for another triple is ignored: the archive is not linked.
    project(&dir, &sha, "x86_64-pc-windows-msvc");
    let other = run(&dir);
    assert!(!other.status.success());
    let _ = std::fs::remove_dir_all(&dir);
}

fn slice_project(dir: &Path, main_body: &str, req: &str) {
    write(
        &dir.join("s.c"),
        "long long sum_i32(const int *p, long long n) { long long s = 0; for (long long i = 0; i < n; i++) s += p[i]; return s; }\n\
         long long sum_str(const unsigned char *p, long long n) { long long s = 0; for (long long i = 0; i < n; i++) s += p[i]; return s; }\n",
    );
    let obj = dir.join("s.o");
    assert!(
        Command::new("clang")
            .args(["-c", "-O1"])
            .arg(dir.join("s.c"))
            .arg("-o")
            .arg(&obj)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("ar")
            .arg("rcs")
            .arg(dir.join("libs.a"))
            .arg(&obj)
            .status()
            .unwrap()
            .success()
    );
    let sha = trout_core::sha256_hex(&std::fs::read(dir.join("libs.a")).unwrap());
    let triple = TargetProfile::host().unwrap().triple;
    write(
        &dir.join("trout.toml"),
        &format!(
            "[package]\nname = \"t\"\nentry = \"src/main.tr\"\n[trust]\nmodules = [\"src/main.tr\"]\n\
             [ffi.s]\nlib = \"s\"\nkind = \"static\"\n\
             [ffi.s.{triple}]\narchive = \"libs.a\"\nsha256 = \"{sha}\"\n"
        ),
    );
    write(
        &dir.join("src/main.tr"),
        &format!(
            "trusted extern \"C\" {{\n    fn sum_i32(xs: Slice[i32]) -> i64 ! FFI\n      {req}\n      ens ret >= 0\n    fn sum_str(s: Str) -> i64 ! FFI\n}}\n{main_body}\n"
        ),
    );
}

#[test]
fn slice_and_str_arguments_cross_the_ffi_as_pointer_and_length() {
    let dir = std::env::temp_dir().join(format!("trout_ffi_slice_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);

    // 1+2+3+4 packed i32 elements plus "AB" (65+66) bytes.
    let main = "fn main() -> i64 ! FFI {\n    let xs: Slice[i32] = [1, 2, 3, 4]\n    sum_i32(xs) + sum_str(\"AB\")\n}";
    slice_project(&dir, main, "req xs.len > 0");
    let ok = run(&dir);
    assert_eq!(
        ok.status.code(),
        Some(141),
        "stderr: {}",
        String::from_utf8_lossy(&ok.stderr)
    );

    // The `req` guard still traps (101) before C runs.
    let main = "fn main() -> i64 ! FFI {\n    let xs: Slice[i32] = [1]\n    sum_i32(xs)\n}";
    slice_project(&dir, main, "req xs.len > 1");
    assert_eq!(run(&dir).status.code(), Some(101));

    // Elements C cannot read as `T*` are rejected at compile time.
    let main = "fn main() -> i64 ! FFI {\n    let xs: Slice[u16] = [1]\n    bad(xs)\n}";
    slice_project(&dir, main, "req xs.len > 0");
    let src = std::fs::read_to_string(dir.join("src/main.tr")).unwrap();
    write(
        &dir.join("src/main.tr"),
        &src.replace(
            "fn sum_str",
            "fn bad(xs: Slice[u16]) -> i64 ! FFI\n    fn sum_str",
        ),
    );
    let bad = run(&dir);
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("C-compatible element layout"));
    let _ = std::fs::remove_dir_all(&dir);
}
