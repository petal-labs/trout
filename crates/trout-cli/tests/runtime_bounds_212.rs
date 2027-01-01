//! Runtime-checked index bounds in contract-free functions (#212): reported by
//! `trout verify`, kept out of MIR's proven map, and still trapping with code 105.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

const REPRO: &str = r#"fn sum_table(t: Slice[u32], xs: Slice[u8]) -> u32 {
    let mut c: u32 = 0
    for i in 0..xs.len {
        c = c ^ t[(xs[i] as i64) & 15]
    }
    c
}

fn sum_local(xs: Slice[u8]) -> u32 {
    let t: Slice[u32] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]
    let mut c: u32 = 0
    for i in 0..xs.len {
        c = c ^ t[(xs[i] as i64) & 15]
    }
    c
}

fn find(xs: Slice[i64], want: i64) -> i64 {
    let mut i: i64 = 0
    while i < xs.len {
        if xs[i] == want {
            return i
        }
        i += 1
    }
    return -1
}

fn main() -> i64 ! IO {
    let xs: Slice[i64] = [3, 5, 7]
    println(find(xs, 7))
    0
}
"#;

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("trout_rb212_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        Dir(d)
    }
    fn cache(&self) -> PathBuf {
        self.0.join("cache")
    }
    fn write(&self, src: &str) -> PathBuf {
        let f = self.0.join("p.tr");
        fs::write(&f, src).unwrap();
        f
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn trout(cache: &Path, args: &[&str], file: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_trout"))
        .env("TROUT_CACHE_DIR", cache)
        .args(args)
        .arg(file)
        .output()
        .unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// The report object text for `symbol`. Keys are sorted, so `obligation_count` opens a report's
/// tail (obligations, then `symbol`); each chunk ends with its own symbol.
fn symbol_json<'a>(json: &'a str, symbol: &str) -> &'a str {
    let key = format!("\"symbol\":\"{symbol}\"");
    json.split("\"obligation_count\"")
        .find(|chunk| chunk.contains(&key))
        .unwrap_or_else(|| panic!("no report for `{symbol}`"))
}

fn compact(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

#[test]
fn verify_prints_runtime_checked() {
    let d = Dir::new("verify");
    let f = d.write(REPRO);
    let out = trout(&d.cache(), &["verify", "--strict"], &f);
    let so = stdout(&out);
    assert!(
        out.status.success(),
        "{so}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        so.contains("sum_table -> proven (4 obligations, 1 runtime-checked)"),
        "{so}"
    );
    assert!(so.contains("[V0104] index_bounds_runtime_checked:"), "{so}");
    assert!(!so.contains("-> unknown"), "{so}");
    assert!(so.contains("0 unknown"), "{so}");
}

#[test]
fn json_marks_runtime_checked() {
    let d = Dir::new("json");
    let f = d.write(REPRO);
    let out = trout(&d.cache(), &["verify", "--strict", "--json"], &f);
    assert!(out.status.success());
    let json = compact(&stdout(&out));
    let table = symbol_json(&json, "sum_table");
    assert_eq!(table.matches("\"runtime_checked\":true").count(), 1);
    let local = symbol_json(&json, "sum_local");
    assert!(!local.contains("runtime_checked"));
    // Report-level count, present only when positive (matches MCP and `doc --json`).
    assert!(table.contains("\"runtime_checked_count\":1"), "{table}");
    assert!(!local.contains("runtime_checked_count"), "{local}");
}

#[test]
fn doc_json_reports_runtime_checked_count() {
    let d = Dir::new("docjson");
    let f = d.write(REPRO);
    let out = trout(
        &d.cache(),
        &[
            "doc",
            "--include-private",
            "--json",
            "-o",
            d.0.join("out").to_str().unwrap(),
        ],
        &f,
    );
    let so = stdout(&out);
    assert!(
        out.status.success(),
        "{so}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json = compact(&so);
    // Items serialize with sorted keys, ending with their own `signature`.
    let item = |name: &str| -> String {
        let key = format!("\"name\":\"{name}\"");
        let start = json
            .find(&key)
            .unwrap_or_else(|| panic!("no item {name}: {json}"));
        let rest = &json[start..];
        let end = rest[key.len()..]
            .find("\"name\":")
            .map_or(rest.len(), |e| e + key.len());
        rest[..end].to_string()
    };
    let table = item("sum_table");
    assert!(table.contains("\"runtime_checked_count\":1"), "{table}");
    let local = item("sum_local");
    assert!(!local.contains("runtime_checked_count"), "{local}");
}

#[test]
fn repro_runs_without_allow_unverified() {
    let d = Dir::new("run");
    let f = d.write(REPRO);
    let out = trout(&d.cache(), &["run"], &f);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stdout(&out), "2\n");
}

#[test]
fn runtime_checked_out_of_bounds_traps() {
    // The index comes from `xs.len`, which the verifier cannot fold into the call, so only
    // the runtime check can catch it.
    let src = r#"fn at(xs: Slice[i64], i: i64) -> i64 {
    xs[i]
}

fn main() -> i64 ! IO {
    let xs: Slice[i64] = [1, 2, 3]
    println(at(xs, xs.len + 2))
    0
}
"#;
    let d = Dir::new("trap");
    let f = d.write(src);
    let v = trout(&d.cache(), &["verify", "--strict"], &f);
    let so = stdout(&v);
    assert!(
        v.status.success(),
        "{so}\n{}",
        String::from_utf8_lossy(&v.stderr)
    );
    assert!(
        so.contains("at -> proven (1 obligation, 1 runtime-checked)"),
        "{so}"
    );
    for args in [&["run"][..], &["run", "--release"][..]] {
        let out = trout(&d.cache(), args, &f);
        assert_eq!(
            out.status.code(),
            Some(105),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn contract_caller_of_runtime_checked_helper() {
    let src = r#"fn helper(xs: Slice[i64], i: i64) -> i64 {
    xs[i]
}

fn caller(n: i64) -> i64
  req n >= 0
  ens ret >= 0
{
    0
}

fn main() -> i64 ! IO {
    let xs: Slice[i64] = [1, 2, 3]
    println(helper(xs, 1) + caller(2))
    0
}
"#;
    let d = Dir::new("caller");
    let f = d.write(src);
    let out = trout(&d.cache(), &["verify", "--strict"], &f);
    let so = stdout(&out);
    assert!(
        out.status.success(),
        "{so}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        so.contains("helper -> proven (1 obligation, 1 runtime-checked)"),
        "{so}"
    );
    // Same status as on main@f8090c4: a helper's runtime check never leaks into `caller`.
    let caller = so
        .lines()
        .find(|l| l.starts_with("caller ->"))
        .unwrap()
        .split(" (sha256")
        .next()
        .unwrap();
    assert_eq!(caller, "caller -> proven (1 obligation)");
}

#[test]
fn warm_cache_replays_runtime_checked() {
    let d = Dir::new("warm");
    let f = d.write(REPRO);
    let cache = d.cache();
    let run = || {
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .env("TROUT_CACHE_DIR", &cache)
            .args(["verify", "--strict", "--json", "--cache-dir"])
            .arg(&cache)
            .arg(&f)
            .output()
            .unwrap();
        assert!(out.status.success());
        compact(&stdout(&out))
    };
    let cold = run();
    let warm = run();
    // `sum_table` and `find` each carry one.
    assert_eq!(cold.matches("\"runtime_checked\":true").count(), 2);
    assert_eq!(warm.matches("\"runtime_checked\":true").count(), 2);
    assert!(cold.contains("\"disk_proof_hits\":0"));
    assert!(
        !warm.contains("\"disk_proof_hits\":0"),
        "the second run must answer from the cache"
    );
}

#[test]
fn prefix_sums_example_unchanged() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/prefix_sums");
    let d = Dir::new("prefix");
    let obj = d.0.join("prefix.o");
    let out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .env("TROUT_CACHE_DIR", d.cache())
        .args(["build", "--backend", "llvm", "--emit-ir", "-o"])
        .arg(&obj)
        .arg(root.join("prefix.spec.tr"))
        .arg(root.join("prefix.tr"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Fully proven functions keep every verified fact in the generated IR.
    let ir = stdout(&out);
    for fact in ["call void @llvm.assume", "ptr noalias %pool", "add nsw i64"] {
        assert!(ir.contains(fact), "{fact}");
    }
    let git = Command::new("git")
        .current_dir(&root)
        .args(["diff", "--exit-code", "--quiet", "--", "."])
        .status()
        .unwrap();
    assert!(git.success(), "examples/prefix_sums changed");
}
