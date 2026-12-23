use std::{fs, process::Command};
use trout_mir::{interp::run_mir_main, lower_to_mir};

const CLIENT: &str = r#"use std::json
fn main() -> i64 ! IO {
    pool p = StackPool::fixed(8192)
    pool empty = StackPool::fixed(0)
    let doc = match json::parse(mut p, " {\"\\uD83D\\uDC1F\":[null,true],\"esc\":\"\\\"\\\\\\/\\b\\f\\n\\r\\t\\u0000\"} ") { Ok(v) => v, Err(_) => return 1 }
    if !match doc.kind() { json::Object => true, _ => false } { return 2 }
    if !doc.has_field("🐟") || match doc.object_len() { Some(n) => n != 2, None => true } { return 3 }
    let pair = match json::field_at(mut p, doc, 0) { Ok(opt) => match opt { Some(x) => x, None => return 4 }, Err(_) => return 5 }
    let (key, arr) = pair
    println(key)
    println(json::raw(arr))
    if match arr.array_len() { Some(n) => n != 2, None => true } { return 6 }
    if !match json::child(arr, 0) { Some(v) => v.is_null(), None => false } { return 7 }
    let flag = match json::child(arr, 1) { Some(v) => v, None => return 8 }
    if !match json::as_bool(flag) { Some(b) => b, None => false } { return 9 }
    let esc = match json::field(doc, "esc") { Some(v) => v, None => return 10 }
    if !match esc.as_str(mut empty) { Err(json::JsonPoolFull) => true, _ => false } { return 11 }
    let s = match json::as_str(mut p, esc) { Ok(opt) => match opt { Some(x) => x, None => return 12 }, Err(_) => return 13 }
    if s.len != 9 { return 14 }
    for i in 0..s.len { println(core::octet(s, i)) }
    let nums = match json::parse(mut p, "[-9223372036854775808,9223372036854775807,-9223372036854775809,9223372036854775808,1.25]") { Ok(v) => v, Err(_) => return 15 }
    for i in 0..5 {
        let n = match json::child(nums, i) { Some(x) => x, None => return 16 }
        match n.as_i64() {
            Some(x) => { if i > 1 { return 17 } println(x) },
            None => if i < 2 { return 18 },
        }
        if i == 4 && !match n.as_f64() { Some(f) => f == 1.25, None => false } { return 19 }
    }
    if !match json::parse(mut p, "\"\\uD83D\"") { Err(json::InvalidJson) => true, _ => false } { return 20 }
    let mut w = match json::writer(mut p, 256) { Ok(v) => v, Err(_) => return 21 }
    if !w.begin_object() || !json::key(mut w, "\"") || !w.begin_array() { return 22 }
    if !json::write_str(mut w, s) || !w.write_raw(arr) || !w.write_i64(i64::MIN) { return 23 }
    if !w.write_u64((-1) as u64) || !w.write_f64(1.5) || !w.write_bool(false) || !w.write_null() { return 24 }
    if !w.end_array() || !json::end_object(mut w) { return 25 }
    let encoded = match w.finish(mut p) { Ok(v) => v, Err(_) => return 26 }
    let again = match json::parse(mut p, encoded) { Ok(v) => v, Err(_) => return 27 }
    let values = match json::field(again, "\"") { Some(x) => x, None => return 28 }
    if !match values.array_len() { Some(n) => n == 7, None => false } { return 29 }
    let string = match json::child(values, 0) { Some(v) => v, None => return 30 }
    let decoded = match string.as_str(mut p) { Ok(opt) => match opt { Some(x) => x, None => return 31 }, Err(_) => return 32 }
    if decoded.len != s.len { return 33 }
    for i in 0..s.len { if core::octet(decoded, i) != core::octet(s, i) { return 34 } }
    for i in 1..7 { let v = match json::child(values, i) { Some(x) => x, None => return 35 } println(v.raw()) }
    let mut small = match json::writer(mut p, 4) { Ok(v) => v, Err(_) => return 36 }
    if small.write_str("oversized") || !small.write_null() { return 37 }
    println(match json::finish(mut p, small) { Ok(v) => v, Err(_) => return 38 })
    0
}"#;

#[test]
fn typed_json_and_bounded_encoding_match_on_all_backends() {
    let dir = std::env::temp_dir().join(format!("trout_std_json_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let source = dir.join("main.tr");
    fs::write(&source, CLIENT).unwrap();
    fs::write(
        dir.join("trout.toml"),
        "[package]\nname = \"json_client\"\nentry = \"main.tr\"\n",
    )
    .unwrap();
    let project = trout_check::resolve_project(&dir).unwrap();
    let files: Vec<_> = project.files.into_iter().map(|(_, _, ast)| ast).collect();
    let mir = lower_to_mir("json_client", &files, &Default::default()).unwrap();
    let result = run_mir_main(&mir, 10_000_000).unwrap();
    assert_eq!(result.ret_i64, 0);
    let expected = concat!(
        "🐟\n[null,true]\n34\n92\n47\n8\n12\n10\n13\n9\n0\n",
        "-9223372036854775808\n9223372036854775807\n",
        "[null,true]\n-9223372036854775808\n18446744073709551615\n1.5\nfalse\nnull\nnull\n"
    );
    assert_eq!(result.stdout_bytes, expected.as_bytes());
    for backend in ["cranelift", "llvm"] {
        let exe = dir.join(backend);
        let build = Command::new(env!("CARGO_BIN_EXE_trout"))
            .args(["build", "--bin", "--backend", backend, "-o"])
            .arg(&exe)
            .arg(&source)
            .output()
            .unwrap();
        assert!(
            build.status.success(),
            "{backend}: {}",
            String::from_utf8_lossy(&build.stderr)
        );
        let run = Command::new(exe).output().unwrap();
        assert_eq!(run.status.code(), Some(0), "{backend}: {run:?}");
        assert_eq!(run.stdout, result.stdout_bytes, "{backend}");
    }
    fs::remove_dir_all(dir).unwrap();
}
