//! Verified slice indexing drops the runtime bounds trap (105); anything the verifier did not
//! prove in bounds keeps it.

use std::fs;
use std::process::Command;

const SRC: &str = "\
pub fn fill(mut xs: Slice[i64], n: i64) -> i64
  req n >= 0 && n <= 1000 && n <= xs.len
  ens ret == n
{
    for i in 0..n
      inv 0 <= i && i <= n
    {
        xs[i] = i
    }
    n
}

pub fn weak(xs: Slice[i64], i: i64) -> i64
  ens ret == 0
{
    let _v = xs[i]
    0
}

@unverified
pub fn poke(mut xs: Slice[i64], i: i64) -> i64 {
    xs[i] = 1
    xs[i]
}

pub fn main() -> i64 ! IO {
    pool p = StackPool::fixed(4096)
    let mut a = match p.try_alloc_slice[i64](4, 0) {
        Ok(s) => s,
        Err(_) => return 1,
    }
    let _ = fill(a, 4)
    poke(a, 9)
}
";

fn trout(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_trout"))
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
}

fn function<'a>(ir: &'a str, name: &str) -> &'a str {
    let start = ir
        .find(&format!("define i64 @trout_{name}("))
        .unwrap_or_else(|| panic!("no `{name}` in IR"));
    let rest = &ir[start..];
    let end = rest[1..].find("\ndefine ").map_or(rest.len(), |e| e + 1);
    &rest[..end]
}

#[test]
fn only_proven_indexes_lose_their_bounds_trap() {
    let dir = std::env::temp_dir().join(format!("trout-bounds-elision-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("trout.toml"),
        "[package]\nname = \"b\"\nversion = \"0.1.0\"\nentry = \"main.tr\"\n",
    )
    .unwrap();
    fs::write(dir.join("main.tr"), SRC).unwrap();

    let build = trout(
        &dir,
        &[
            "build",
            "--allow-unverified",
            "--release",
            "--emit-ir",
            "--bin",
            "-o",
            "b",
        ],
    );
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let ir = String::from_utf8_lossy(&build.stdout);
    let trap = "trout_rt_trap(i64 105)";
    assert!(
        !function(&ir, "fill").contains(trap),
        "verified loop kept a trap"
    );
    assert!(
        function(&ir, "weak").contains(trap),
        "unproven index lost its trap"
    );
    assert!(
        function(&ir, "poke").contains(trap),
        "@unverified lost its trap"
    );

    let run = Command::new(dir.join("b")).output().unwrap();
    assert_eq!(run.status.code(), Some(105));
    fs::remove_dir_all(dir).unwrap();
}
