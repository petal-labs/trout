//! A caller is charged every effect the code its call reaches may perform: a call through
//! a spec path (`P::g()`) is charged the effects of the impl member it runs, not only the
//! spec declaration's (#91).

use std::path::PathBuf;
use std::process::{Command, Output};

fn trout(args: &[&str], file: &PathBuf) -> Output {
    Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(args)
        .arg(file)
        .env("TROUT_CACHE_DIR", file.with_extension("cache"))
        .output()
        .expect("trout binary failed to start")
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn write_program(label: &str, src: &str) -> PathBuf {
    let file = std::env::temp_dir().join(format!(
        "trout_effect_hiding_{label}_{}.tr",
        std::process::id()
    ));
    std::fs::write(&file, src).unwrap();
    file
}

fn clean_up(file: &PathBuf) {
    let _ = std::fs::remove_file(file);
    let _ = std::fs::remove_dir_all(file.with_extension("cache"));
}

const SPEC_P: &str = "spec P {\n    pub fn g() -> i64\n}\n\n";

const STRUCT_S: &str = "struct S {\n    v: i64,\n}\n\n";

const IMPL_P_FOR_S: &str =
    "impl P for S {\n    pub fn g() -> i64 ! IO {\n        println(4242)\n        1\n    }\n}\n\n";

const MAIN: &str = "fn main() -> i64 ! IO {\n    println(pure_caller())\n    0\n}\n";

fn caller(effects: &str) -> String {
    format!("pub fn pure_caller() -> i64{effects} {{\n    P::g()\n}}\n\n")
}

/// `check` refuses the pure caller with E0316, and `run` never performs the hidden I/O.
fn assert_hidden_io_refused(label: &str, src: &str) {
    let file = write_program(label, src);
    let check = trout(&["check"], &file);
    let out = text(&check);
    assert!(!check.status.success(), "{label}: check passed:\n{out}");
    assert!(out.contains("E0316"), "{label}: {out}");
    assert!(out.contains("call to P::g requires ! IO"), "{label}: {out}");
    let run = trout(&["run"], &file);
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert!(
        !run.status.success(),
        "{label}: run passed:\n{}",
        text(&run)
    );
    assert!(!stdout.contains("4242"), "{label}: {stdout}");
    clean_up(&file);
}

#[test]
fn spec_path_call_is_charged_the_impl_effects() {
    let src = format!("{SPEC_P}{STRUCT_S}{IMPL_P_FOR_S}{}{MAIN}", caller(""));
    assert_hidden_io_refused("spec_first", &src);
}

#[test]
fn spec_path_charge_does_not_depend_on_declaration_order() {
    let src = format!("{IMPL_P_FOR_S}{SPEC_P}{STRUCT_S}{}{MAIN}", caller(""));
    assert_hidden_io_refused("impl_first", &src);
}

#[test]
fn spec_path_caller_declaring_the_effect_still_runs() {
    let src = format!("{SPEC_P}{STRUCT_S}{IMPL_P_FOR_S}{}{MAIN}", caller(" ! IO"));
    let file = write_program("declared", &src);
    let check = trout(&["check"], &file);
    assert!(check.status.success(), "check failed:\n{}", text(&check));
    let run = trout(&["run"], &file);
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert!(run.status.success(), "run failed:\n{}", text(&run));
    assert!(stdout.contains("4242"), "{stdout}");
    clean_up(&file);
}

#[test]
fn spec_path_async_effect_variable_is_charged_as_async() {
    let src = format!(
        "{SPEC_P}{STRUCT_S}impl P for S {{\n    pub fn g[!E: Async]() -> i64 ! E {{\n        1\n    }}\n}}\n\n{}\
         fn main() -> i64 {{\n    pure_caller()\n}}\n",
        caller("")
    );
    let file = write_program("async_var", &src);
    let check = trout(&["check"], &file);
    let out = text(&check);
    assert!(!check.status.success(), "check passed:\n{out}");
    assert!(out.contains("E0316"), "{out}");
    assert!(out.contains("Async"), "{out}");
    clean_up(&file);
}
