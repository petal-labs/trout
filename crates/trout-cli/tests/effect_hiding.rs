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

#[test]
fn spec_path_charge_applies_to_the_type_spelling_too() {
    let src = format!(
        "{SPEC_P}{STRUCT_S}{IMPL_P_FOR_S}pub fn pure_caller() -> i64 {{\n    S::g()\n}}\n\n{MAIN}"
    );
    let file = write_program("type_spelling", &src);
    let check = trout(&["check"], &file);
    let out = text(&check);
    assert!(!check.status.success(), "check passed:\n{out}");
    assert!(out.contains("E0316"), "{out}");
    clean_up(&file);
}

// #92: a `.m()` call whose receiver type the checker does not know (a closure parameter)
// may be any method named `m`, so it answers for all of them.

const STRUCTS_SU: &str = "struct S {\n    v: i64,\n}\n\nstruct U {\n    v: i64,\n}\n\n";

const IMPL_S_PURE: &str = "impl S {\n    pub fn m(self) -> i64 {\n        1\n    }\n}\n\n";

const IMPL_U_IO: &str =
    "impl U {\n    pub fn m(self) -> i64 ! IO {\n        println(4242)\n        2\n    }\n}\n\n";

const MAKE_APPLY: &str = "fn make() -> U {\n    U { v: 0 }\n}\n\n\
     fn apply(f: fn(U) -> i64, u: U) -> i64 {\n    f(u)\n}\n\n";

fn receiver_program(impls: &str, body: &str) -> String {
    format!(
        "{STRUCTS_SU}{impls}{MAKE_APPLY}pub fn pure_caller() -> i64 {{\n    {body}\n}}\n\n{MAIN}"
    )
}

/// `check` refuses the pure caller with E0316 for `! IO`, and `run` never prints 4242.
fn assert_unresolved_io_refused(label: &str, src: &str) {
    let file = write_program(label, src);
    let check = trout(&["check"], &file);
    let out = text(&check);
    assert!(!check.status.success(), "{label}: check passed:\n{out}");
    assert!(out.contains("E0316"), "{label}: {out}");
    assert!(out.contains("requires ! IO"), "{label}: {out}");
    let run = trout(&["run"], &file);
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert!(!stdout.contains("4242"), "{label}: {stdout}");
    clean_up(&file);
}

#[test]
fn unresolved_receiver_call_is_charged_every_same_named_method() {
    let src = receiver_program(
        &format!("{IMPL_S_PURE}{IMPL_U_IO}"),
        "apply(|u| u.m(), make())",
    );
    assert_unresolved_io_refused("unresolved_s_first", &src);
}

#[test]
fn unresolved_receiver_charge_does_not_depend_on_declaration_order() {
    let src = receiver_program(
        &format!("{IMPL_U_IO}{IMPL_S_PURE}"),
        "apply(|u| u.m(), make())",
    );
    assert_unresolved_io_refused("unresolved_u_first", &src);
}

#[test]
fn typed_receiver_keeps_its_own_method_effects() {
    let src = receiver_program(
        &format!("{IMPL_S_PURE}{IMPL_U_IO}"),
        "let s = S { v: 0 }\n    s.m()",
    );
    let file = write_program("typed_receiver", &src);
    let check = trout(&["check"], &file);
    assert!(check.status.success(), "check failed:\n{}", text(&check));
    clean_up(&file);
}

#[test]
fn unresolved_receiver_reaches_impl_effects_behind_a_spec_method() {
    let src = format!(
        "spec Q {{\n    fn q(self) -> i64\n}}\n\n{STRUCTS_SU}\
         impl Q for U {{\n    pub fn q(self) -> i64 ! IO {{\n        println(4242)\n        2\n    }}\n}}\n\n\
         {MAKE_APPLY}pub fn pure_caller() -> i64 {{\n    apply(|u| u.q(), make())\n}}\n\n{MAIN}"
    );
    let file = write_program("spec_method", &src);
    let check = trout(&["check"], &file);
    let out = text(&check);
    assert!(!check.status.success(), "check passed:\n{out}");
    assert!(out.contains("E0316"), "{out}");
    clean_up(&file);
}

#[test]
fn unresolved_receiver_call_to_an_unverified_method_is_refused_under_strict() {
    let src = receiver_program(
        &format!(
            "{IMPL_S_PURE}impl U {{\n    @unverified\n    pub fn m(self) -> i64 {{\n        2\n    }}\n}}\n\n"
        ),
        "apply(|u| u.m(), make())",
    );
    let file = write_program("unverified_strict", &src);
    let strict = trout(&["check", "--strict"], &file);
    let out = text(&strict);
    assert!(!strict.status.success(), "strict check passed:\n{out}");
    assert!(out.contains("V0301"), "{out}");
    // `check` is strict by default; the taint is only an audit entry without it.
    let lenient = trout(&["check", "--no-strict"], &file);
    assert!(
        lenient.status.success(),
        "check failed:\n{}",
        text(&lenient)
    );
    clean_up(&file);
}

#[test]
fn typed_receiver_is_not_tainted_by_another_types_unverified_method() {
    let src = receiver_program(
        &format!(
            "{IMPL_S_PURE}impl U {{\n    @unverified\n    pub fn m(self) -> i64 {{\n        2\n    }}\n}}\n\n"
        ),
        "let s = S { v: 0 }\n    s.m()",
    );
    let file = write_program("typed_untainted", &src);
    let strict = trout(&["check", "--strict"], &file);
    assert!(
        strict.status.success(),
        "strict check failed:\n{}",
        text(&strict)
    );
    clean_up(&file);
}

#[test]
fn unresolved_receiver_reaches_impl_effects_behind_a_spec_method_declared_later() {
    let src = format!(
        "{STRUCTS_SU}impl Q for U {{\n    pub fn q(self) -> i64 ! IO {{\n        println(4242)\n        2\n    }}\n}}\n\n\
         spec Q {{\n    fn q(self) -> i64\n}}\n\n\
         {MAKE_APPLY}pub fn pure_caller() -> i64 {{\n    apply(|u| u.q(), make())\n}}\n\n{MAIN}"
    );
    let file = write_program("spec_method_later", &src);
    let check = trout(&["check"], &file);
    let out = text(&check);
    assert!(!check.status.success(), "check passed:\n{out}");
    assert!(out.contains("E0316"), "{out}");
    clean_up(&file);
}

/// `check` (strict by default) refuses the program with V0301; `--no-strict` accepts it.
fn assert_strict_taint(label: &str, src: &str) {
    let file = write_program(label, src);
    let strict = trout(&["check"], &file);
    let out = text(&strict);
    assert!(
        !strict.status.success(),
        "{label}: strict check passed:\n{out}"
    );
    assert!(out.contains("V0301"), "{label}: {out}");
    let lenient = trout(&["check", "--no-strict"], &file);
    assert!(
        lenient.status.success(),
        "{label}: check failed:\n{}",
        text(&lenient)
    );
    clean_up(&file);
}

const CALL_IT_MAIN: &str = "pub fn call_it[T: Q](t: T) -> i64 {\n    t.q(1)\n}\n\n\
     fn main() -> i64 ! IO {\n    println(call_it(U { v: 0 }))\n    0\n}\n";

#[test]
fn bounded_call_to_an_unverified_generic_impl_is_refused_under_strict() {
    let src = format!(
        "spec Q {{\n    fn q[T](self, x: T) -> i64\n}}\n\n{STRUCTS_SU}\
         impl Q for U {{\n    @unverified\n    pub fn q[T](self, x: T) -> i64 {{\n        2\n    }}\n}}\n\n{CALL_IT_MAIN}"
    );
    assert_strict_taint("bounded_generic", &src);
}

#[test]
fn bounded_call_to_an_unverified_impl_is_refused_under_strict() {
    let src = format!(
        "spec Q {{\n    fn q(self, x: i64) -> i64\n}}\n\n{STRUCTS_SU}\
         impl Q for U {{\n    @unverified\n    pub fn q(self, x: i64) -> i64 {{\n        2\n    }}\n}}\n\n{CALL_IT_MAIN}"
    );
    assert_strict_taint("bounded_plain", &src);
}

#[test]
fn typed_call_to_an_unverified_method_is_refused_under_strict() {
    let src = format!(
        "{STRUCTS_SU}impl U {{\n    @unverified\n    pub fn m(self) -> i64 {{\n        2\n    }}\n}}\n\n\
         pub fn caller() -> i64 {{\n    let u = U {{ v: 0 }}\n    u.m()\n}}\n\n\
         fn main() -> i64 ! IO {{\n    println(caller())\n    0\n}}\n"
    );
    assert_strict_taint("typed_unverified", &src);
}

#[test]
fn spec_path_charges_a_system_effect_named_variable() {
    let src = format!(
        "{SPEC_P}{STRUCT_S}impl P for S {{\n    pub fn g[!IO]() -> i64 ! IO {{\n        println(4242)\n        1\n    }}\n}}\n\n{}{MAIN}",
        caller("")
    );
    let file = write_program("system_named_var", &src);
    let check = trout(&["check"], &file);
    let out = text(&check);
    assert!(!check.status.success(), "check passed:\n{out}");
    assert!(out.contains("E0316"), "{out}");
    assert!(out.contains("requires ! IO"), "{out}");
    clean_up(&file);
}

const IMPL_U_ASYNC: &str = "impl U {\n    pub fn m(self) -> i64 ! Async {\n        2\n    }\n}\n\n";

#[test]
fn typed_call_in_a_sync_callback_is_not_charged_another_types_async() {
    let src = format!(
        "{STRUCTS_SU}{IMPL_S_PURE}{IMPL_U_ASYNC}\
         fn apply(f: fn(i64) -> i64, x: i64) -> i64 {{\n    f(x)\n}}\n\n\
         pub fn caller() -> i64 {{\n    apply(|x| {{\n        let s = S {{ v: x }}\n        s.m()\n    }}, 1)\n}}\n\n\
         fn main() -> i64 ! IO {{\n    println(caller())\n    0\n}}\n"
    );
    let file = write_program("typed_sync_callback", &src);
    let check = trout(&["check"], &file);
    assert!(check.status.success(), "check failed:\n{}", text(&check));
    clean_up(&file);
}

#[test]
fn unresolved_call_in_a_sync_callback_answers_for_an_async_same_named_method() {
    let src = format!(
        "{STRUCTS_SU}{IMPL_S_PURE}{IMPL_U_ASYNC}{MAKE_APPLY}\
         pub fn caller() -> i64 {{\n    apply(|u| u.m(), make())\n}}\n\n\
         fn main() -> i64 ! IO {{\n    println(caller())\n    0\n}}\n"
    );
    let file = write_program("unresolved_sync_callback", &src);
    let check = trout(&["check"], &file);
    let out = text(&check);
    assert!(!check.status.success(), "check passed:\n{out}");
    assert!(out.contains("E0316"), "{out}");
    clean_up(&file);
}

#[test]
fn spec_path_value_passed_as_a_callback_is_charged() {
    let src = format!(
        "{SPEC_P}{STRUCT_S}{IMPL_P_FOR_S}fn apply(f: fn() -> i64) -> i64 {{\n    f()\n}}\n\n\
         pub fn pure_caller() -> i64 {{\n    apply(P::g)\n}}\n\n{MAIN}"
    );
    let file = write_program("spec_path_value", &src);
    let check = trout(&["check"], &file);
    let out = text(&check);
    assert!(!check.status.success(), "check passed:\n{out}");
    assert!(out.contains("E0316"), "{out}");
    clean_up(&file);
}

#[test]
fn grouped_unresolved_callee_is_charged() {
    let src = receiver_program(
        &format!("{IMPL_S_PURE}{IMPL_U_IO}"),
        "apply(|u| (u.m)(), make())",
    );
    let file = write_program("grouped_callee", &src);
    let check = trout(&["check"], &file);
    let out = text(&check);
    assert!(!check.status.success(), "check passed:\n{out}");
    assert!(out.contains("E0316"), "{out}");
    clean_up(&file);
}

#[test]
fn typed_self_call_to_an_unverified_method_is_refused_under_strict() {
    let src = "struct U {\n    v: i64,\n}\n\n\
         impl U {\n    @unverified\n    pub fn w(self) -> i64 {\n        2\n    }\n\n\
         \x20   pub fn a(self) -> i64 {\n        self.w()\n    }\n}\n\n\
         fn main() -> i64 ! IO {\n    let u = U { v: 0 }\n    println(u.a())\n    0\n}\n";
    assert_strict_taint("typed_self", src);
}

#[test]
fn typed_call_on_a_generic_struct_to_an_unverified_method_is_refused_under_strict() {
    let src = "struct B[T] {\n    v: T,\n}\n\n\
         impl B[T] {\n    @unverified\n    pub fn w(self) -> i64 {\n        2\n    }\n}\n\n\
         pub fn caller() -> i64 {\n    let b = B { v: 1 }\n    b.w()\n}\n\n\
         fn main() -> i64 ! IO {\n    println(caller())\n    0\n}\n";
    assert_strict_taint("typed_generic_struct", src);
}

#[test]
fn contract_typed_call_keeps_its_own_effects() {
    let src = format!(
        "{STRUCTS_SU}{IMPL_S_PURE}impl U {{\n    pub fn m(self) -> i64 ! Thread {{\n        2\n    }}\n}}\n\n\
         pub fn guarded(s: S) -> i64\n    req s.m() > 0\n{{\n    1\n}}\n\n\
         fn main() -> i64 ! IO {{\n    println(guarded(S {{ v: 0 }}))\n    0\n}}\n"
    );
    let file = write_program("contract_typed", &src);
    let check = trout(&["check"], &file);
    assert!(check.status.success(), "check failed:\n{}", text(&check));
    clean_up(&file);
}
