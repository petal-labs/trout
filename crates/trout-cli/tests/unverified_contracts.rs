//! `req`/`ens` on an `@unverified` function are enforced at run time (traps 101 / 102),
//! and forms the runtime cannot evaluate are refused by `trout check`.

use std::process::Command;

fn run(subcmd: &str, main_body: &str, extra: &str) -> (Option<i32>, String) {
    let dir = std::env::temp_dir().join(format!(
        "trout_unv_{}_{}",
        std::process::id(),
        main_body.len() + extra.len()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("a.tr");
    std::fs::write(
        &file,
        format!(
            "@unverified\npub fn f(x: i64) -> i64\n  req x > 0\n  ens ret > 100\n{{ x }}\n{extra}\n\
             @unverified\npub fn main() -> i64 {{ {main_body} }}\n"
        ),
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .arg(subcmd)
        .arg(&file)
        .output()
        .unwrap();
    let text =
        String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    (out.status.code(), text)
}

#[test]
fn unverified_req_and_ens_trap_at_run_time() {
    assert_eq!(run("run", "f(0 - 5)", "").0, Some(101));
    assert_eq!(run("run", "f(50)", "").0, Some(102));
    assert_eq!(run("run", "f(300) - 300", "").0, Some(0));
}

#[test]
fn old_and_quantifiers_are_refused_in_runtime_contracts() {
    let extra = "@unverified\npub fn g(x: i64) -> i64\n  ens ret == old(x)\n{ x }\n\
                 @unverified\npub fn h(x: i64) -> i64\n  req forall i in 0..3 => x > i\n{ x }\n";
    let (code, text) = run("check", "0", extra);
    assert_ne!(code, Some(0), "{text}");
    assert!(text.contains("V0302") && text.contains("old(..)"), "{text}");
    assert!(text.contains("quantifier"), "{text}");
}
