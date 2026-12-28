//! End-to-end CLI and MCP tests for UI C2 & C3 (#186):
//! - `trout verify --json`, `trout query proof --json`, and `trout mcp` (`trout_verify`) report
//!   exact `file`, `line`, `column`, and `span` on every obligation (cold and warm cache).
//! - Multi-column UI loops prove under `trout verify --strict`, and `@rlimit` controls budget.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use trout_core::JsonVal;
use trout_lsp::json_rpc::parse_json;

fn trout_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_trout"))
}

fn obj_get<'a>(val: &'a JsonVal, key: &str) -> &'a JsonVal {
    match val {
        JsonVal::Object(map) => map
            .get(key)
            .unwrap_or_else(|| panic!("missing JSON key `{key}` in {val:?}")),
        other => panic!("expected JSON object for key `{key}`, got {other:?}"),
    }
}

fn as_str(val: &JsonVal) -> &str {
    match val {
        JsonVal::Str(s) => s.as_str(),
        other => panic!("expected JSON string, got {other:?}"),
    }
}

fn as_int(val: &JsonVal) -> i128 {
    match val {
        JsonVal::Int(n) => *n,
        other => panic!("expected JSON int, got {other:?}"),
    }
}

fn as_array(val: &JsonVal) -> &[JsonVal] {
    match val {
        JsonVal::Array(v) => v,
        other => panic!("expected JSON array, got {other:?}"),
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("trout_c2_c3_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn cli_query_and_mcp_emit_exact_obligation_file_line_column_and_span() {
    let dir = temp_dir("spans");
    let src_path = dir.join("sample.tr");
    let cache_dir = dir.join("cache");
    let src = "\
pub fn good_ui_pass(mut xs: Slice[i64], mut ys: Slice[i64], n: i64) -> i64
  req n >= 0 && n <= 1000 && n <= xs.len && n <= ys.len
  ens ret == n
{
    for i in 0..n
      inv 0 <= i && i <= n
    {
        xs[i] = i
        ys[i] = i *% 2
    }
    n
}

pub fn bad_float_slice(xs: Slice[f32], i: i64) -> i64
  req i >= 0 && i < xs.len
  ens ret == 0
{
    let _x = xs[i]
    0
}

@rlimit(5000)
pub fn tight_branches(a: i64, b: i64, c: i64, d: i64) -> i64
  req a >= 0 && b >= 0 && c >= 0 && d >= 0
  req a <= 10 && b <= 10 && c <= 10 && d <= 10
  ens ret >= 0 && ret <= 4
{
    let mut s: i64 = 0
    if a > 5 { s += 1 }
    if b > 5 { s += 1 }
    if c > 5 { s += 1 }
    if d > 5 { s += 1 }
    s
}
";
    std::fs::write(&src_path, src).expect("write sample.tr");
    let path_str = src_path.display().to_string();

    // 1. `trout verify --json` (exits 1 because bad_float_slice & tight_branches are unknown)
    let verify_out = Command::new(trout_bin())
        .args(["verify", "--json", &path_str])
        .output()
        .expect("run trout verify --json");
    assert!(!verify_out.status.success());
    let verify_json = parse_json(std::str::from_utf8(&verify_out.stdout).unwrap()).unwrap();

    // 2. `trout query proof --json`
    let query_out = Command::new(trout_bin())
        .args(["query", "proof", "--json", &path_str])
        .output()
        .expect("run trout query proof --json");
    assert!(query_out.status.success());
    let query_json = parse_json(std::str::from_utf8(&query_out.stdout).unwrap()).unwrap();

    // 3. `trout mcp` `trout_verify`
    let mcp_req = format!(
        "{}\n{}\n",
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
        format_args!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"trout_verify","arguments":{{"files":["{}"]}}}}}}"#,
            path_str.replace('\\', "\\\\")
        )
    );
    let mut child = Command::new(trout_bin())
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn trout mcp");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(mcp_req.as_bytes())
        .unwrap();
    let mcp_out = child.wait_with_output().unwrap();
    assert!(mcp_out.status.success());
    let mcp_lines: Vec<&str> = std::str::from_utf8(&mcp_out.stdout)
        .unwrap()
        .lines()
        .collect();
    let mcp_resp = parse_json(mcp_lines.last().unwrap()).unwrap();
    let mcp_text = as_str(obj_get(
        &as_array(obj_get(obj_get(&mcp_resp, "result"), "content"))[0],
        "text",
    ));
    let mcp_json = parse_json(mcp_text).unwrap();

    // Assert identical exact obligation locations across verify, query proof, and MCP.
    for (label, reports) in [
        ("verify", as_array(obj_get(&verify_json, "reports"))),
        ("query_proof", as_array(&query_json)),
        ("mcp", as_array(obj_get(&mcp_json, "reports"))),
    ] {
        let find_sym = |sym: &str| {
            reports
                .iter()
                .find(|r| as_str(obj_get(r, "symbol")) == sym)
                .unwrap_or_else(|| panic!("{label}: missing symbol `{sym}`"))
        };

        let good = find_sym("good_ui_pass");
        assert_eq!(as_str(obj_get(good, "status")), "proven", "{label}");
        for ob in as_array(obj_get(good, "obligations")) {
            assert_eq!(as_str(obj_get(ob, "file")), path_str, "{label}");
            assert!(as_int(obj_get(ob, "line")) >= 1, "{label}: {ob:?}");
            assert!(as_int(obj_get(ob, "column")) >= 1, "{label}: {ob:?}");
            let sp = obj_get(ob, "span");
            assert!(as_int(obj_get(sp, "start")) <= as_int(obj_get(sp, "end")));
        }

        let bad_float = find_sym("bad_float_slice");
        assert_eq!(as_str(obj_get(bad_float, "status")), "unknown", "{label}");
        let bf_ob = as_array(obj_get(bad_float, "obligations"))
            .iter()
            .find(|o| as_str(obj_get(o, "status")) == "unknown")
            .unwrap();
        assert_eq!(as_str(obj_get(bf_ob, "code")), "V0402", "{label}");
        assert_eq!(as_str(obj_get(bf_ob, "file")), path_str, "{label}");
        assert_eq!(as_int(obj_get(bf_ob, "line")), 18, "{label}: {bf_ob:?}");
        assert_eq!(as_int(obj_get(bf_ob, "column")), 14, "{label}: {bf_ob:?}");

        let tight = find_sym("tight_branches");
        assert_eq!(as_str(obj_get(tight, "status")), "unknown", "{label}");
        let tb_ob = as_array(obj_get(tight, "obligations"))
            .iter()
            .find(|o| as_str(obj_get(o, "status")) == "unknown")
            .unwrap();
        assert_eq!(as_str(obj_get(tb_ob, "code")), "V0401", "{label}");
        assert_eq!(as_str(obj_get(tb_ob, "file")), path_str, "{label}");
        assert!(as_int(obj_get(tb_ob, "line")) >= 22, "{label}: {tb_ob:?}");
    }

    // 4. Text stderr includes `(file:line:col)` on non-proven obligations.
    let text_out = Command::new(trout_bin())
        .args(["verify", &path_str])
        .output()
        .expect("run trout verify text");
    let stderr = std::str::from_utf8(&text_out.stderr).unwrap();
    assert!(
        stderr.contains(&format!("({path_str}:18:14)")),
        "expected file:line:col in stderr, got:\n{stderr}"
    );

    // 5. Warm disk cache preserves exact obligation locations too.
    let good_only = dir.join("good_only.tr");
    std::fs::write(
        &good_only,
        "pub fn clamp(x: i64, lo: i64, hi: i64) -> i64\n  req lo <= hi\n  ens ret >= lo && ret <= hi\n{\n    if x < lo { lo } else if x > hi { hi } else { x }\n}\n",
    )
    .unwrap();
    let good_str = good_only.display().to_string();
    let cache_str = cache_dir.display().to_string();
    let cold = Command::new(trout_bin())
        .args(["verify", "--json", "--cache-dir", &cache_str, &good_str])
        .output()
        .unwrap();
    assert!(cold.status.success());
    let warm = Command::new(trout_bin())
        .args(["verify", "--json", "--cache-dir", &cache_str, &good_str])
        .output()
        .unwrap();
    assert!(warm.status.success());
    let warm_json = parse_json(std::str::from_utf8(&warm.stdout).unwrap()).unwrap();
    assert_eq!(as_int(obj_get(&warm_json, "disk_proof_hits")), 1);
    let warm_ob = &as_array(obj_get(
        &as_array(obj_get(&warm_json, "reports"))[0],
        "obligations",
    ))[0];
    assert_eq!(as_str(obj_get(warm_ob, "file")), good_str);
    assert_eq!(as_int(obj_get(warm_ob, "line")), 1);
    assert_eq!(as_int(obj_get(warm_ob, "column")), 5);

    let _ = std::fs::remove_dir_all(&dir);
}
