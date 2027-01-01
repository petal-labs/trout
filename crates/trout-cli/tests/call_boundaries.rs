//! Run the same boundary cases through the CLI for different call forms.
//! A blank obligation list must never count as a successful check of the caller.
use std::process::Command;
use trout_core::JsonVal;
use trout_lsp::json_rpc::{json_bool, json_obj_get, json_str, parse_json};

const SPEND: &str = "fn spend(left: i64) -> i64 req left >= 1 ens ret >= 0 { left - 1 }";
const BUDGET: &str = "spec Budget { pub fn spend(left: i64) -> i64 req left >= 1 ens ret >= 0 }
    impl Budget { pub fn spend(left: i64) -> i64 { left - 1 } }";
const METHOD: &str = "struct Budget { amount: i64 }
    impl Budget { fn spend(self) -> i64 req self.amount >= 1 { self.amount - 1 } }";
const APPLY: &str = "fn apply(f: fn(i64) -> i64, v: i64) -> i64 { f(v) }";

#[test]
fn strict_verification_agrees_at_the_precondition_boundary() {
    let path = std::env::temp_dir().join(format!("trout_boundary_{}.tr", std::process::id()));
    let exercise = |decls: &str, body: &str, minimum: i64| {
        for offset in [-4, -2, -1, 0, 1, 6] {
            let body = body.replace("INPUT", &(minimum + offset).to_string());
            let src = format!("{decls}\nfn main() -> i64 ! IO {{ {body} }}\n");
            std::fs::write(&path, &src).unwrap();
            let out = Command::new(env!("CARGO_BIN_EXE_trout"))
                .args(["verify", "--strict", "--json"])
                .arg(&path)
                .output()
                .unwrap();
            let json = String::from_utf8(out.stdout).unwrap();
            let result = parse_json(&json).unwrap();
            let Some(JsonVal::Array(reports)) = json_obj_get(&result, "reports") else {
                panic!("{src}\n{json}");
            };
            let caller = reports
                .iter()
                .find(|r| json_obj_get(r, "symbol").and_then(json_str) == Some("main"))
                .expect("main report");
            assert_eq!(out.status.success(), offset >= 0, "{src}\n{json}");
            let Some(JsonVal::Array(checks)) = json_obj_get(caller, "obligations") else {
                panic!("{src}\n{json}");
            };
            let status = if offset < 0 { "refuted" } else { "proven" };
            assert!(
                checks.iter().any(|check| {
                    json_obj_get(check, "code").and_then(json_str) == Some("V0101")
                        && json_obj_get(check, "status").and_then(json_str) == Some(status)
                }),
                "{src}\n{json}"
            );
            if offset < 0 {
                let validated = json_obj_get(caller, "counterexample")
                    .and_then(|c| json_obj_get(c, "validated"))
                    .and_then(json_bool);
                assert_eq!(validated, Some(true), "{src}\n{json}");
            }
        }
    };
    exercise(SPEND, "spend(INPUT)", 1);
    exercise(BUDGET, "Budget::spend(INPUT)", 1);
    exercise(BUDGET, "spend(INPUT)", 1);

    exercise(&format!("{SPEND}\n{APPLY}"), "apply(spend, INPUT)", 1);
    exercise(
        &format!("{BUDGET}\n{APPLY}"),
        "apply(Budget::spend, INPUT)",
        1,
    );
    exercise(BUDGET, "let _ = spend(INPUT)\n 0", 1);
    exercise(SPEND, "let f = spend\n f(INPUT)", 1);
    exercise(METHOD, "let b = Budget { amount: INPUT }\n b.spend()", 1);
    exercise(
        &METHOD.replace("spend", "remaining"),
        "let b = Budget { amount: INPUT }\n b.remaining()",
        1,
    );
    exercise(SPEND, "if true { spend(INPUT) } else { 0 }", 1);
    exercise(
        "spec B { pub fn spend(n: i64) -> i64 ens ret == n - 1 }
        impl B { pub fn spend(n: i64) -> i64 req n >= 1 { n - 1 } }",
        "B::spend(INPUT)",
        1,
    );
    exercise(
        &format!("{SPEND}\nfn call(f: fn(i64) -> i64, n: i64) ! IO {{ println(f(n)) }}"),
        "call(spend, INPUT)\n 0",
        1,
    );
    exercise(
        "fn book(mut p: @stack) -> i64 ! Alloc(p) req p.remaining() >= 128 { 0 }",
        "pool p = StackPool::fixed(INPUT)\n book(mut p)",
        128,
    );
    exercise(
        "",
        "pool p = StackPool::fixed(INPUT)\n let a = p.alloc_slice[i64](4, 0)\n a.len",
        55,
    );

    // Cases that previously lost enough information to return unknown.
    exercise(SPEND, "let f = |x| spend(x)\n f(INPUT)", 1);
    exercise(
        &format!("{SPEND}\n{APPLY}"),
        "apply(|x| spend(x), INPUT)",
        1,
    );
    exercise(
        SPEND,
        "let f = if true { spend } else { spend }\n f(INPUT)",
        1,
    );
    exercise(SPEND, "let f = { spend }\n f(INPUT)", 1);
    exercise(
        &format!("{SPEND}\nfn choose() -> fn(i64) -> i64 {{ spend }}"),
        "let f = choose()\n f(INPUT)",
        1,
    );
    exercise(METHOD, "Budget { amount: INPUT }.spend()", 1);
    exercise(SPEND, "match 1 { 1 => spend(INPUT), _ => 0, }", 1);
    exercise(SPEND, "let pair = (spend(INPUT), 2)\n 0", 1);
    exercise(SPEND, "spend((INPUT) as i64)", 1);
    exercise(SPEND, "spend(INPUT / 2)", 2);
    exercise(
        SPEND,
        "let mut n = INPUT\n for i in 0..2 { spend(n)\n n -= 1 }\n 0",
        2,
    );
    exercise(
        "",
        "pool p = StackPool::fixed(INPUT)\n for i in 0..2 { let xs = p.alloc_slice[i64](4, 0) }\n 0",
        110,
    );
    std::fs::remove_file(path).unwrap();
}

#[test]
fn malformed_member_calls_are_resolution_errors_even_with_valid_inputs() {
    let path = std::env::temp_dir().join(format!("trout_call_shape_{}.tr", std::process::id()));
    for (decls, call, reason) in [
        (SPEND, "stats::spend(N)", "stats::spend"),
        (
            METHOD,
            "let b = Budget { amount: N }\n Budget::spend(b)",
            "requires a receiver",
        ),
        (BUDGET, "Budget.spend(N)", "Budget::spend"),
        (
            BUDGET,
            "Budget::spend[i64](N)",
            "expects 0 explicit type arguments",
        ),
        (SPEND, "spend[i64](N)", "expects 0 explicit type arguments"),
    ] {
        for n in ["0", "1"] {
            let src = format!("{decls}\nfn main() -> i64 {{ {} }}", call.replace('N', n));
            std::fs::write(&path, &src).unwrap();
            for cmd in ["check", "verify"] {
                let out = Command::new(env!("CARGO_BIN_EXE_trout"))
                    .args([cmd, "--strict", "--json"])
                    .arg(&path)
                    .output()
                    .unwrap();
                let json = String::from_utf8(out.stdout).unwrap();
                assert!(
                    !out.status.success()
                        && json.contains(if call.starts_with("stats::") {
                            "E0319"
                        } else {
                            "E0216"
                        })
                        && json.contains(reason),
                    "{src}\n{json}"
                );
                if cmd == "verify" {
                    let result = parse_json(&json).unwrap();
                    assert_eq!(
                        json_obj_get(&result, "verified").and_then(json_bool),
                        Some(false)
                    );
                    assert_eq!(
                        json_obj_get(&result, "reports"),
                        Some(&JsonVal::Array(vec![]))
                    );
                }
            }
        }
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_local_receiver_and_a_generic_free_function_can_shadow_a_static_member() {
    let path = std::env::temp_dir().join(format!("trout_call_shadow_{}.tr", std::process::id()));
    let src = format!(
        "
        fn spend[T](left: T) -> T {{ left }}
        {BUDGET}
        struct Wallet {{ coins: i64 }}
        impl Wallet {{ fn spend(self) -> i64 {{ self.coins }} }}
        fn apply(f: fn(Wallet) -> i64, w: Wallet) -> i64 {{ f(w) }}
        fn main() -> i64 {{
            let w = Wallet {{ coins: spend[i64](1) }}
            let s = apply(|Budget| Budget.spend(), w)
            Budget::spend(1)
        }}"
    );
    std::fs::write(&path, &src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["check", "--strict"])
        .arg(&path)
        .output()
        .unwrap();
    std::fs::remove_file(path).unwrap();
    assert!(
        out.status.success(),
        "{src}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
