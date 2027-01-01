use std::path::PathBuf;
use std::process::Command;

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
fn strict_verification_and_native_runs_enforce_nested_call_preconditions() {
    check_spend_calls(
        "fn spend(left: i64) -> i64 req left >= 1 ens ret >= 0 { left - 1 }
        fn main() -> i64 ! IO { println(spend(0))\n 0 }",
    );
    check_spend_calls(
        "spec Budget { pub fn spend(left: i64) -> i64 req left >= 1 ens ret >= 0 }
        impl Budget { pub fn spend(left: i64) -> i64 { left - 1 } }
        fn main() -> i64 ! IO { println(Budget::spend(0))\n 0 }",
    );
    check_spend_calls(
        "spec Budget { pub fn spend(left: i64) -> i64 req left >= 1 }
        impl Budget { pub fn spend(left: i64) -> i64 { left - 1 } }
        fn main() -> i64 ! IO { println(Budget::spend(0))\n 0 }",
    );
    check_spend_calls(
        "fn spend(left: i64) -> i64 req left >= 1 { left - 1 }
        fn apply(f: fn(i64) -> i64, n: i64) -> i64 { f(n) }
        fn main() -> i64 ! IO { println(apply(spend, 0))\n 0 }",
    );
}

fn check_spend_calls(program: &str) {
    let path = std::env::temp_dir().join(format!("trout_budget_{}.tr", std::process::id()));
    let trout = |args: &[&str]| {
        Command::new(trout_bin())
            .args(args)
            .arg(&path)
            .output()
            .unwrap()
    };
    std::fs::write(&path, program).unwrap();
    let bad = trout(&["verify", "--strict", "--json"]);
    let json = String::from_utf8(bad.stdout).unwrap();
    assert!(!bad.status.success(), "{json}");
    assert!(
        json.contains("\"verified\": false") && json.contains("\"V0101\""),
        "{json}"
    );
    assert!(
        json.contains("\"validated\": true") && json.contains("\"left\": \"0\""),
        "{json}"
    );
    for args in [&["run"][..], &["run", "--release"]] {
        let run = trout(args);
        assert!(!run.status.success() && run.stdout.is_empty(), "{run:?}");
    }

    std::fs::write(
        &path,
        program
            .replace("spend(0)", "spend(10)")
            .replace("apply(spend, 0)", "apply(spend, 10)"),
    )
    .unwrap();
    let good = trout(&["verify", "--strict", "--json"]);
    assert!(good.status.success(), "{good:?}");
    assert!(
        String::from_utf8(good.stdout)
            .unwrap()
            .contains("\"call_precondition\"")
    );
    let run = trout(&["run"]);
    assert!(run.status.success(), "{run:?}");
    assert_eq!(run.stdout, b"9\n");
    std::fs::remove_file(path).unwrap();
}

#[test]
fn native_calls_and_callbacks_execute_the_verified_member() {
    let path = std::env::temp_dir().join(format!("trout_members_{}.tr", std::process::id()));
    let program = "fn spend(n: i64) -> i64 req n >= 0 { n }
        spec A { pub fn spend(n: i64) -> i64 req n >= 1 ens ret >= 0 }
        impl A { pub fn spend(n: i64) -> i64 { n - 1 } }
        spec B { pub fn spend(n: i64) -> i64 req n >= 2 ens ret >= 0 }
        impl B { pub fn spend(n: i64) -> i64 { n - 2 } }
        fn apply(f: fn(i64) -> i64, n: i64) -> i64 { f(n) }
        fn main() -> i64 ! IO {
            println(spend(0))
            println(A::spend(1))
            println(B::spend(2))
            println(apply(A::spend, 1))
            0
        }";
    std::fs::write(&path, program).unwrap();
    for args in [&["run"][..], &["run", "--release"]] {
        let run = Command::new(trout_bin())
            .args(args)
            .arg(&path)
            .output()
            .unwrap();
        assert!(run.status.success(), "{run:?}");
        assert_eq!(run.stdout, b"0\n0\n0\n0\n");
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn cli_verifies_and_runs_general_contracts_and_refutes_mutant() {
    let path = repo_root().join("examples/runnable/verified_contracts.tr");

    // 1. Canonical format check
    let fmt = Command::new(trout_bin())
        .args(["fmt", "--check", path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        fmt.status.success(),
        "verified_contracts.tr must pass `trout fmt --check`: {}",
        String::from_utf8_lossy(&fmt.stderr)
    );

    // 2. Formal verification via general AST-to-SMT Farkas + trout-kernel
    let verify = Command::new(trout_bin())
        .args(["verify", "--json", path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        verify.status.success(),
        "verified_contracts.tr must formally verify: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
    let v_json = String::from_utf8(verify.stdout).unwrap();
    assert!(v_json.contains("\"verified\": true"));
    assert!(v_json.contains("\"Vault::credit\""));
    assert!(v_json.contains("\"clamp\""));
    assert!(v_json.contains("\"reserve_units\""));
    assert!(v_json.contains("\"abs_i64\""));

    // 3. Compile & execute identically across Cranelift dev and LLVM O3 release
    let cl = Command::new(trout_bin())
        .args(["run", "--backend", "cranelift", path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(cl.status.success());

    let ll = Command::new(trout_bin())
        .args(["run", "--release", path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(ll.status.success());

    let expected = "75\n100\n45\n19\n";
    assert_eq!(String::from_utf8(cl.stdout).unwrap(), expected);
    assert_eq!(String::from_utf8(ll.stdout).unwrap(), expected);

    // 4. Mutant refutation gate: corrupt `clamp` so upper bound fails -> MUST exit non-zero with V0104 + validated counterexample!
    let tmp = std::env::temp_dir().join(format!("trout_p6_mutant_{}.tr", std::process::id()));
    let mutant = r#"
pub fn clamp(x: i64, lo: i64, hi: i64) -> i64
  req lo <= hi
  ens ret >= lo && ret <= hi
{
    if x < lo {
        lo
    } else {
        x
    }
}
"#;
    std::fs::write(&tmp, mutant).unwrap();
    let bad = Command::new(trout_bin())
        .args(["verify", "--json", tmp.to_str().unwrap()])
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&tmp);
    assert!(
        !bad.status.success(),
        "corrupted clamp MUST fail `trout verify`"
    );
    let bad_out = String::from_utf8(bad.stdout).unwrap();
    assert!(bad_out.contains("\"verified\": false"));
    assert!(bad_out.contains("\"V0104\""));
    assert!(bad_out.contains("\"validated\": true"));
}
