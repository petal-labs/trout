use std::collections::BTreeMap;
use trout_mir::{MirModule, interp::run_mir_main, lower_to_mir};
use trout_syntax::parse_source;

fn compile(body: &str) -> MirModule {
    let file = parse_source(body).unwrap();
    lower_to_mir("entry", &[file], &BTreeMap::new()).unwrap()
}

fn evaluate(body: &str) -> i64 {
    let mir = compile(&format!("fn main() -> i64 {{ {body} }}"));
    run_mir_main(&mir, 50_000).unwrap().ret_i64
}

#[test]
fn copied_utf8_bytes_use_the_destination_pool_and_report_exhaustion() {
    for (capacity, expected) in [(255, 4), (16, -1)] {
        let body = format!(
            r#"
            pool p = StackPool::fixed({capacity})
            let copied = Bytes::from_str(mut p, "fish")
            match copied {{
                Ok(b) => if b == "fish" {{ b.len }} else {{ -2 }},
                Err(_) => -1,
            }}"#
        );
        assert_eq!(evaluate(&body), expected);
    }
}

#[test]
fn branches_short_circuit_and_match_scalars_without_evaluating_other_arms() {
    assert_eq!(
        evaluate(
            "let a = [10, 20, 30]\n let i = 1\n if (i > 0 && a[i] == 20) || 1 / 0 > 2 { 42 } else { 0 }"
        ),
        42
    );
    assert_eq!(evaluate("match 3 { 0 => 10, 3 => 30, _ => 99, }"), 30);
    assert_eq!(evaluate("match true { false => 1, true => 2, }"), 2);
    assert_eq!(evaluate("let (a,b) = (2,3)\n a * 10 + b"), 23);
    assert_eq!(
        evaluate("let floats = [1.5, 4.5]\n (floats[0] + floats[1]) as i64"),
        6
    );
}

#[test]
fn pool_metadata_and_structured_control_flow_are_preserved() {
    let body = "
        let mut slots = SlotPool::fixed(3)
        let before = slots.len() + slots.retired_count()
        let _ = slots.try_insert(9)
        let arena = ArenaPool::fixed(4)
        let mut i = 0
        let mut acc = 0
        while i < 10 {
            i += 1
            if i == 2 { continue }
            if i > 4 { break }
            acc += i
        }
        before + slots.len() + arena.cap() + acc";
    assert_eq!(evaluate(body), 13);
}

#[test]
fn arithmetic_traps_and_step_limits_are_reported() {
    for (expr, message) in [
        ("1 / 0", "division by zero"),
        ("1 % 0", "remainder by zero"),
    ] {
        let mir = compile(&format!("fn main() -> i64 {{ {expr} }}"));
        assert!(
            run_mir_main(&mir, 100)
                .unwrap_err()
                .message
                .contains(message)
        );
    }
    let mir = compile("fn main() -> i64 { let mut i = 0\n while i < 10 { i += 1 }\n i }");
    assert!(
        run_mir_main(&mir, 1)
            .unwrap_err()
            .message
            .contains("step limit")
    );
}

#[test]
fn lowering_rejects_invalid_operations_before_emitting_mir() {
    for (body, message) in [
        ("self", "outside method"),
        ("missing", "unknown identifier"),
        ("unknown = 42\n 0", "assignment to unknown variable"),
        ("break", "outside loop"),
        ("continue", "outside loop"),
        ("let add = |a, b| a + b\n add(1)", "expected 2 args"),
        ("Bytes::from_str()", "requires 2 arguments"),
        ("Bytes::from_str(0, \"x\")", "pool variable"),
        ("layout_of[i64]()", "requires length"),
    ] {
        let file = parse_source(&format!("fn main() -> i64 {{ {body} }}")).unwrap();
        let err = lower_to_mir("entry", &[file], &BTreeMap::new()).unwrap_err();
        assert!(err.message.contains(message), "{body}: {err}");
    }
}
