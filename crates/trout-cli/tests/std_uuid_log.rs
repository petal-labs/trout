mod wasm_support;

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use trout_check::TargetProfile;
use trout_mir::{interp::run_mir_main, lower_to_mir};

fn temp_dir(label: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "trout_std_uuid_log_{label}_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn trout_bin() -> &'static str {
    env!("CARGO_BIN_EXE_trout")
}

fn run_on_all_backends(label: &str, source: &str) {
    let dir = temp_dir(label);
    fs::write(
        dir.join("trout.toml"),
        format!("[package]\nname=\"{label}\"\nentry=\"main.tr\"\n"),
    )
    .unwrap();
    fs::write(dir.join("main.tr"), source).unwrap();

    // 1. MIR interpreter
    let project = trout_check::resolve_project(&dir).expect("resolve project for MIR");
    let files = project
        .files
        .into_iter()
        .map(|(_, _, ast)| ast)
        .collect::<Vec<_>>();
    let mir = lower_to_mir(label, &files, &Default::default()).expect("lower to MIR");
    let got = run_mir_main(&mir, 200_000_000).expect("run MIR main");
    assert_eq!(got.ret_i64, 0, "{label}: MIR returned {}", got.ret_i64);

    // 2. Cranelift & LLVM -O3 (--release)
    for (backend_label, args) in [
        ("cranelift", vec!["run", "--backend", "cranelift"]),
        (
            "llvm_release",
            vec!["run", "--backend", "llvm", "--release"],
        ),
    ] {
        let output = Command::new(trout_bin())
            .args(&args)
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{label} ({backend_label}) failed: status={:?}\nstdout={}\nstderr={}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // 3. WebAssembly (when toolchain + runtime are installed)
    for target in [TargetProfile::WASM32_WASIP1, TargetProfile::WASM32_UNKNOWN] {
        if wasm_support::available(target) && wasm_support::runtime_available(target) {
            let output = Command::new(trout_bin())
                .args(["run", "--target", target.triple])
                .current_dir(&dir)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{label} ({}) failed: status={:?}\nstdout={}\nstderr={}",
                target.triple,
                output.status.code(),
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    let _ = fs::remove_dir_all(&dir);
}

const UUID_PURE_SUITE: &str = r#"use std::collections
use std::uuid

fn main() -> i64 {
    pool p = StackPool::fixed(16384)

    if !uuid::nil().is_nil() { return 1 }
    if !uuid::max().is_max() { return 2 }

    // RFC 9562 v5 test vectors
    let v5_ex = uuid::new_v5(uuid::namespace_dns(), "www.example.com")
    if v5_ex.version() != 5 { return 3 }
    if !match v5_ex.variant() { uuid::Rfc9562 => true, _ => false } { return 4 }
    let v5_ex_str = match v5_ex.format(mut p) { Ok(s) => s, Err(_) => return 5 }
    if !v5_ex_str.eq("2ed6657d-e927-568b-95e1-2665a8aea6a2") { return 6 }

    let v5_py = uuid::new_v5(uuid::namespace_dns(), "python.org")
    let v5_py_str = match v5_py.format(mut p) { Ok(s) => s, Err(_) => return 7 }
    if !v5_py_str.eq("886313e1-3b8a-5372-9b90-0c9aee199e5d") { return 8 }

    // RFC 9562 v8 SHA-256 vector
    let v8_ex = uuid::new_v8_sha256(uuid::namespace_dns(), "www.example.com")
    if v8_ex.version() != 8 { return 9 }
    let v8_ex_str = match v8_ex.format(mut p) { Ok(s) => s, Err(_) => return 10 }
    if !v8_ex_str.eq("5c146b14-3c52-8afd-938a-375d0df1fbf6") { return 11 }

    // Parse canonical, simple hex, and URN forms
    let p1 = match uuid::parse("2ED6657D-E927-568B-95E1-2665A8AEA6A2") { Ok(u) => u, Err(_) => return 12 }
    let p2 = match uuid::parse("2ed6657de927568b95e12665a8aea6a2") { Ok(u) => u, Err(_) => return 13 }
    let p3 = match uuid::parse("urn:uuid:2ed6657d-e927-568b-95e1-2665a8aea6a2") { Ok(u) => u, Err(_) => return 14 }
    if !p1.eq(v5_ex) || !p2.eq(v5_ex) || !p3.eq(v5_ex) { return 15 }

    let urn_out = match v5_ex.format_urn(mut p) { Ok(s) => s, Err(_) => return 16 }
    if !urn_out.eq("urn:uuid:2ed6657d-e927-568b-95e1-2665a8aea6a2") { return 17 }
    let simple_out = match v5_ex.format_simple(mut p) { Ok(s) => s, Err(_) => return 18 }
    if !simple_out.eq("2ed6657de927568b95e12665a8aea6a2") { return 19 }
    let upper_out = match v5_ex.format_upper(mut p) { Ok(s) => s, Err(_) => return 20 }
    if !upper_out.eq("2ED6657D-E927-568B-95E1-2665A8AEA6A2") { return 21 }

    // Bytes and u128 round-trip
    if !uuid::from_u128(v5_ex.to_u128()).eq(v5_ex) { return 22 }
    let raw = match v5_ex.to_bytes(mut p) { Ok(b) => b, Err(_) => return 23 }
    let from_raw = match uuid::from_bytes(raw) { Ok(u) => u, Err(_) => return 24 }
    if !from_raw.eq(v5_ex) { return 25 }

    // UUIDv7 deterministic ordering + HashMap/BTreeMap keys
    let t1 = uuid::v7_from_parts(1700000000000, 10, 20)
    let t2 = uuid::v7_from_parts(1700000000001, 0, 0)
    if !t1.cmp(t2).is_less() { return 26 }
    if match t1.timestamp_ms() { Some(ms) => ms != 1700000000000, None => true } { return 27 }

    let mut hm = match collections::hash_map[uuid::Uuid, i64](mut p, 16) { Ok(m) => m, Err(_) => return 28 }
    if !hm.insert(t1, 101) || !hm.insert(t2, 202) { return 29 }
    if match hm.get(t1) { Some(v) => v != 101, None => true } { return 30 }
    if match hm.get(t2) { Some(v) => v != 202, None => true } { return 31 }

    let mut bm = match collections::btree_map[uuid::Uuid, i64](mut p, 16) { Ok(m) => m, Err(_) => return 32 }
    if !bm.insert(t2, 202) || !bm.insert(t1, 101) { return 33 }
    if match bm.get(t1) { Some(v) => v != 101, None => true } { return 34 }

    // ULID parse/format/aliases/ordering/overflow/map keys
    let u_ref = match uuid::ulid_parse("01ARZ3NDEKTSV4RRFFQ69G5FAV") { Ok(u) => u, Err(_) => return 35 }
    if u_ref.timestamp_ms() != 1469922850259 { return 36 }
    let u_alias = match uuid::ulid_parse("oiarz3ndektsv4rrffq69g5fav") { Ok(u) => u, Err(_) => return 37 }
    if !u_ref.eq(u_alias) { return 38 }
    let u_fmt = match u_ref.format(mut p) { Ok(s) => s, Err(_) => return 39 }
    if !u_fmt.eq("01ARZ3NDEKTSV4RRFFQ69G5FAV") { return 40 }
    if !match uuid::ulid_parse("80000000000000000000000000") { Err(_) => true, Ok(_) => false } { return 41 }

    let u1 = uuid::ulid_from_parts(1700000000000, 1, 2)
    let u2 = uuid::ulid_from_parts(1700000000001, 0, 0)
    if !u1.cmp(u2).is_less() { return 42 }
    if !uuid::ulid_from_uuid(u1.to_uuid()).eq(u1) { return 43 }

    let mut um = match collections::btree_map[uuid::Ulid, i64](mut p, 16) { Ok(m) => m, Err(_) => return 44 }
    if !um.insert(u2, 2) || !um.insert(u1, 1) { return 45 }
    if match um.get(u1) { Some(v) => v != 1, None => true } { return 46 }

    0
}
"#;

const LOG_PURE_SUITE: &str = r#"use std::io
use std::json
use std::log
use std::time
use std::uuid

fn main() -> i64 {
    pool p = StackPool::fixed(32768)

    // Level ordering and parsing
    if !log::Trace.cmp(log::Info).is_less() { return 1 }
    if !log::Info.enabled(log::Warn) || log::Info.enabled(log::Debug) { return 2 }
    if log::Off.enabled(log::Error) { return 3 }
    let parsed_lvl = match log::parse_level("  WARNING ") { Ok(l) => l, Err(_) => return 4 }
    if !parsed_lvl.eq(log::Warn) { return 5 }
    if !match log::parse_level("nope") { Err(_) => true, Ok(_) => false } { return 6 }

    // Composing std::uuid + std::log in a pure in-memory BytesCursor (no ! Clock / ! IO / ! FS)
    let req_id = uuid::v7_from_parts(1700000000123, 7, 99)
    let req_str = match req_id.format(mut p) { Ok(s) => s, Err(_) => return 7 }
    let trace_ulid = uuid::ulid_from_parts(1700000000123, 3, 4)
    let trace_str = match trace_ulid.format(mut p) { Ok(s) => s, Err(_) => return 8 }

    let sink_buf = match Bytes::try_alloc(mut p, 2048, 0) { Ok(b) => b, Err(_) => return 9 }
    let mut lg = log::logger_with_limit(move io::write_cursor(sink_buf), log::Info, log::Logfmt, 1024)
    let ts = Some(time::SystemTime { secs: 1700000000, nanos: 0 })

    // Debug record is filtered out before writing
    if match lg.debug_at(mut p, ts, "api", "ignored", log::no_fields()) { Ok(b) => b, Err(_) => true } { return 10 }

    let fields: Slice[log::Field] = [
        log::field_str("req_id", req_str),
        log::field_str("ulid", trace_str),
        log::field_str("note", "a=\"b\"\nc"),
        log::field_i64("status", 200),
        log::field_u64("bytes", 512),
        log::field_f64("ms", 2.5),
        log::field_bool("cached", false),
    ]
    if !match lg.info_at(mut p, ts, "api::v1", "ok done", fields) { Ok(b) => b, Err(_) => false } { return 11 }

    // Also emit a JSON-lines record with a non-finite float (must serialize as valid JSON null)
    lg.set_format(log::Json)
    let nan_val: f64 = 0.0 / 0.0
    let jfields: Slice[log::Field] = [
        log::field_str("req_id", req_str),
        log::field_f64("ratio", nan_val),
        log::field_i64("code", -7),
    ]
    if !match lg.error_at(mut p, ts, "api::v1", "bad \"quote\"\nline", jfields) { Ok(b) => b, Err(_) => false } { return 12 }
    if !match lg.flush() { Ok(b) => b, Err(_) => false } { return 13 }

    let cursor = lg.into_inner()
    let out = match Str::from_bytes(mut p, cursor.written()) { Ok(s) => s, Err(_) => return 14 }

    // Split the two captured lines at the first newline
    let mut split = -1
    for i in 0..out.len {
        if core::octet(out, i) == 10 && split < 0 {
            split = i
        }
    }
    if split <= 0 || split + 1 >= out.len { return 15 }

    let line1 = match core::view(out, 0, split) { Some(s) => s, None => return 16 }
    let line2 = match core::view(out, split + 1, out.len - 1) { Some(s) => s, None => return 17 }

    // Line 1 is logfmt
    if core::octet(line1, 0) != 116 { return 18 } // 't' from ts=

    // Line 2 is valid JSON that parses cleanly and round-trips req_id back to Uuid
    let doc = match json::parse(mut p, line2) { Ok(v) => v, Err(_) => return 19 }
    let got_req_str = match doc.field("req_id") {
        Some(v) => match v.as_str(mut p) {
            Ok(opt) => match opt { Some(s) => s, None => return 20 },
            Err(_) => return 21,
        },
        None => return 22,
    }
    let got_req = match uuid::parse(got_req_str) { Ok(u) => u, Err(_) => return 23 }
    if !got_req.eq(req_id) { return 24 }
    if !match doc.field("ratio") { Some(v) => v.is_null(), None => false } { return 25 }
    if match doc.field("code") { Some(v) => match v.as_i64() { Some(n) => n != -7, None => true }, None => true } { return 26 }

    // RecordTooLarge check
    if !match log::format_logfmt(mut p, ts, log::Info, "t", "too long message", fields, 12) {
        Err(e) => match e { log::RecordTooLarge => true, _ => false },
        Ok(_) => false,
    } { return 27 }

    0
}
"#;

#[test]
fn std_uuid_across_backends() {
    run_on_all_backends("std_uuid_pure", UUID_PURE_SUITE);
}

#[test]
fn std_log_across_backends() {
    run_on_all_backends("std_log_pure", LOG_PURE_SUITE);
}

#[test]
fn std_uuid_log_native_effects_and_sinks() {
    let dir = temp_dir("native_effects");
    let log_file = dir.join("events.jsonl");
    let log_file_escaped = log_file.to_string_lossy().replace('\\', "\\\\");

    let source = format!(
        r#"use std::fs
use std::json
use std::log
use std::uuid

fn main() -> i64 ! Clock, Rand, Env, IO, FS {{
    pool p = StackPool::fixed(32768)

    // Live OS entropy UUIDv4 + CSPRNG UUIDv4
    let a4 = match uuid::new_v4() {{ Ok(u) => u, Err(_) => return 1 }}
    let b4 = match uuid::new_v4_secure() {{ Ok(u) => u, Err(_) => return 2 }}
    if a4.version() != 4 || b4.version() != 4 {{ return 3 }}
    if a4.eq(b4) {{ return 4 }}

    // Live wall-clock UUIDv7 and ULID
    let v7 = match uuid::new_v7() {{ Ok(u) => u, Err(_) => return 5 }}
    let ul = match uuid::ulid_new() {{ Ok(u) => u, Err(_) => return 6 }}
    if match v7.timestamp_ms() {{ Some(ms) => ms < 1700000000000, None => true }} {{ return 7 }}
    if ul.timestamp_ms() < 1700000000000 {{ return 8 }}

    // TROUT_LOG environment variable lookup
    let lvl = match log::level_from_env() {{ Ok(l) => l, Err(_) => return 9 }}
    if !lvl.eq(log::Debug) {{ return 10 }}

    // Stderr logger (! IO)
    let mut err_log = log::stderr_logger(lvl, log::Logfmt)
    let rid = match v7.format(mut p) {{ Ok(s) => s, Err(_) => return 11 }}
    let ef: Slice[log::Field] = [log::field_str("rid", rid)]
    if !match err_log.debug(mut p, "cli", "stderr ready", ef) {{ Ok(b) => b, Err(_) => false }} {{ return 12 }}

    // File sink logger (! FS)
    let f = match fs::create(mut p, "{log_file_escaped}") {{ Ok(h) => h, Err(_) => return 13 }}
    let mut file_log = log::logger(move f, log::Info, log::Json)
    if !match file_log.info(mut p, "file_sink", "persisted", ef) {{ Ok(b) => b, Err(_) => false }} {{ return 14 }}
    if !match file_log.flush() {{ Ok(b) => b, Err(_) => false }} {{ return 15 }}
    let f_back = file_log.into_inner()
    let _ = f_back.close()

    // Read file back and validate JSON-lines content
    let text = match fs::read_to_str(mut p, "{log_file_escaped}") {{ Ok(s) => s, Err(_) => return 16 }}
    if text.len < 2 || core::octet(text, text.len - 1) != 10 {{ return 17 }}
    let body = match core::view(text, 0, text.len - 1) {{ Some(v) => v, None => return 18 }}
    let doc = match json::parse(mut p, body) {{ Ok(v) => v, Err(_) => return 19 }}
    let msg_val = match doc.field("msg") {{
        Some(v) => match v.as_str(mut p) {{
            Ok(opt) => match opt {{ Some(s) => s, None => return 20 }},
            Err(_) => return 21,
        }},
        None => return 22,
    }}
    if !msg_val.eq("persisted") {{ return 23 }}
    0
}}
"#
    );

    fs::write(
        dir.join("trout.toml"),
        "[package]\nname=\"native_effects\"\nentry=\"main.tr\"\n",
    )
    .unwrap();
    fs::write(dir.join("main.tr"), source).unwrap();

    for (backend_label, args) in [
        ("cranelift", vec!["run", "--backend", "cranelift"]),
        (
            "llvm_release",
            vec!["run", "--backend", "llvm", "--release"],
        ),
    ] {
        let _ = fs::remove_file(&log_file);
        let output = Command::new(trout_bin())
            .args(&args)
            .env("TROUT_LOG", "debug")
            .current_dir(&dir)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "native_effects ({backend_label}) failed: status={:?}\nstdout={}\nstderr={stderr}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
        );
        assert!(
            stderr.contains("level=debug target=cli msg=\"stderr ready\" rid="),
            "expected structured stderr logfmt line on {backend_label}, got: {stderr}"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn std_uuid_log_sim_test_determinism() {
    let dir = temp_dir("sim_determinism");
    let source = r#"use std::clock
use std::io
use std::log
use std::uuid

@sim_test
fn replayable_uuid_and_log_capture() ! Clock, Rand, Async {
    pool p = StackPool::fixed(16384)
    let id1 = match uuid::new_v4() { Ok(u) => u, Err(_) => { assert(false); return } }
    let v7_1 = match uuid::new_v7() { Ok(u) => u, Err(_) => { assert(false); return } }
    let ul_1 = match uuid::ulid_new() { Ok(u) => u, Err(_) => { assert(false); return } }

    // CSPRNG unavailable in @sim_test
    assert(match uuid::new_v4_secure() {
        Err(e) => match e { uuid::EntropyUnavailable => true, _ => false },
        Ok(_) => false,
    })

    let buf = match Bytes::try_alloc(mut p, 1024, 0) { Ok(b) => b, Err(_) => { assert(false); return } }
    let mut lg = log::logger_with_limit(move io::write_cursor(buf), log::Info, log::Logfmt, 512)
    let s1 = match id1.format(mut p) { Ok(s) => s, Err(_) => { assert(false); return } }
    let f1: Slice[log::Field] = [log::field_str("id", s1)]
    assert(match lg.info(mut p, "sim", "start", f1) { Ok(b) => b, Err(_) => false })

    assert(clock::sleep_ms(1000).await)
    let v7_2 = match uuid::new_v7() { Ok(u) => u, Err(_) => { assert(false); return } }
    let ul_2 = match uuid::ulid_new() { Ok(u) => u, Err(_) => { assert(false); return } }
    assert(v7_1.cmp(v7_2).is_less())
    assert(ul_1.cmp(ul_2).is_less())

    lg.set_format(log::Json)
    assert(match lg.warn(mut p, "sim", "done", log::no_fields()) { Ok(b) => b, Err(_) => false })

    let cursor = lg.into_inner()
    let text = match Str::from_bytes(mut p, cursor.written()) { Ok(s) => s, Err(_) => { assert(false); return } }
    assert(text.len > 40)
    // First line begins at simulated epoch 1970-01-01T00:00:00Z, second at 1970-01-01T00:00:01Z.
    assert_eq(core::octet(text, 0), 116)
}
"#;
    fs::write(
        dir.join("trout.toml"),
        "[package]\nname=\"sim_det\"\nentry=\"main.tr\"\n",
    )
    .unwrap();
    fs::write(dir.join("main.tr"), source).unwrap();

    for (backend_label, args) in [
        (
            "cranelift",
            vec!["test", "--backend", "cranelift", "--seed", "0x12345678"],
        ),
        (
            "llvm_release",
            vec![
                "test",
                "--backend",
                "llvm",
                "--release",
                "--seed",
                "0x12345678",
            ],
        ),
    ] {
        let output = Command::new(trout_bin())
            .args(&args)
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "sim_determinism ({backend_label}) failed: status={:?}\nstdout={}\nstderr={}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let _ = fs::remove_dir_all(&dir);
}
