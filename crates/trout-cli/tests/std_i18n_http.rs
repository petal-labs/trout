//! End-to-end integration tests for `std::i18n::http` (#297):
//! - RFC 9110 §12.5.4 `Accept-Language` parsing, integer thousandths `q`, stable ties,
//!   repeated fields, mixed case, specific `q=0` exclusions, wildcard rules, RFC 4647 lookup,
//!   explicit overrides, bounded limits, and distinct absent/malformed/all-excluded/unsupported outcomes
//! - Identical locale decisions across native (Cranelift + LLVM release) and live freestanding WebAssembly
//! - HTTP/1.1 shared-cache integration test alternating two languages for the same URL without leakage,
//!   preserving `Vary: Accept-Encoding`, keeping `Vary: *` intact, and enforcing `Cache-Control: private`
//!   on personalized responses
//! - Hot-path isolation proof: disabled negotiation imports zero `std::i18n` symbols into `std::http`

mod wasm_support;

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};
use trout_check::TargetProfile;
use trout_core::JsonVal;
use trout_llvm::NativeScratch;
use trout_lsp::json_rpc::{json_obj_get, parse_json};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root")
}

fn run_native(file: &Path, flags: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .arg("run")
        .args(flags)
        .arg(file)
        .output()
        .expect("run trout program");
    assert!(
        out.status.success(),
        "flags={flags:?} status={} stdout={} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn json_str<'a>(obj: &'a JsonVal, key: &str) -> &'a str {
    match json_obj_get(obj, key) {
        Some(JsonVal::Str(s)) => s.as_str(),
        other => panic!("expected string for key {key:?}, got {other:?}"),
    }
}

fn json_opt_str<'a>(obj: &'a JsonVal, key: &str) -> Option<&'a str> {
    match json_obj_get(obj, key) {
        Some(JsonVal::Str(s)) => Some(s.as_str()),
        None => None,
        other => panic!("expected optional string for key {key:?}, got {other:?}"),
    }
}

fn json_int(obj: &JsonVal, key: &str) -> i64 {
    match json_obj_get(obj, key) {
        Some(JsonVal::Int(n)) => i64::try_from(*n).expect("i64 range"),
        other => panic!("expected int for key {key:?}, got {other:?}"),
    }
}

fn json_opt_int(obj: &JsonVal, key: &str) -> Option<i64> {
    match json_obj_get(obj, key) {
        Some(JsonVal::Int(n)) => Some(i64::try_from(*n).expect("i64 range")),
        None => None,
        other => panic!("expected optional int for key {key:?}, got {other:?}"),
    }
}

fn json_bool(obj: &JsonVal, key: &str) -> bool {
    match json_obj_get(obj, key) {
        Some(JsonVal::Bool(b)) => *b,
        other => panic!("expected bool for key {key:?}, got {other:?}"),
    }
}

fn json_arr<'a>(obj: &'a JsonVal, key: &str) -> &'a [JsonVal] {
    match json_obj_get(obj, key) {
        Some(JsonVal::Array(xs)) => xs.as_slice(),
        other => panic!("expected array for key {key:?}, got {other:?}"),
    }
}

fn format_str_slice(vals: &[JsonVal]) -> String {
    let items: Vec<String> = vals
        .iter()
        .map(|v| match v {
            JsonVal::Str(s) => format!("{s:?}"),
            _ => panic!("expected string element"),
        })
        .collect();
    format!("[{}]", items.join(", "))
}

fn override_expr(kind: &str, tag: &str) -> String {
    match kind {
        "none" => "i18n_http::OverrideNone".to_string(),
        "route" => format!("i18n_http::OverrideRoute({tag:?})"),
        "user" => format!("i18n_http::OverrideUser({tag:?})"),
        other => panic!("unexpected override_kind {other:?}"),
    }
}

fn config_expr(policy: &str, default_locale: &str) -> String {
    match policy {
        "default" => format!("i18n_http::default_negotiation_config({default_locale:?})"),
        "strict" => format!("i18n_http::strict_negotiation_config({default_locale:?})"),
        "choice" => format!("i18n_http::choice_negotiation_config({default_locale:?})"),
        other => panic!("unexpected policy {other:?}"),
    }
}

#[test]
fn accept_language_fixture_vectors_match_identically_on_native_and_wasm() {
    let fixture_text = include_str!("fixtures/i18n/accept-language-v1-vectors.json");
    let root = parse_json(fixture_text).expect("parse accept-language-v1-vectors.json");
    assert_eq!(
        json_str(&root, "schema"),
        "trout.i18n.http.accept_language.v1"
    );

    let mut code = String::from(
        "use std::i18n::http as i18n_http\n\nfn main() -> i64 ! IO {\n    let mut checked = 0\n",
    );
    let mut expected_stdout = String::new();

    // 1. RFC 9110 qvalue parsing cases.
    for row in json_arr(&root, "qvalue_cases") {
        let input = json_str(row, "input");
        let valid = json_bool(row, "valid");
        if valid {
            let want = json_int(row, "thousandths");
            code.push_str(&format!(
                "    match i18n_http::parse_q_thousandths({input:?}) {{\n        Some(v) => {{\n            if (v as i64) != {want} {{ return 10 }}\n            println(v as i64)\n        }},\n        None => return 11,\n    }}\n    checked += 1\n"
            ));
            expected_stdout.push_str(&format!("{want}\n"));
        } else {
            code.push_str(&format!(
                "    match i18n_http::parse_q_thousandths({input:?}) {{\n        None => println(\"invalid_q\"),\n        Some(_) => return 12,\n    }}\n    checked += 1\n"
            ));
            expected_stdout.push_str("invalid_q\n");
        }
    }

    // 2. Pure negotiation cases (runs identically on Cranelift, LLVM release, and freestanding Wasm).
    for row in json_arr(&root, "negotiation_cases") {
        let name = json_str(row, "name");
        let headers_lit = format_str_slice(json_arr(row, "headers"));
        let supported_lit = format_str_slice(json_arr(row, "supported"));
        let ov_expr = override_expr(
            json_str(row, "override_kind"),
            json_str(row, "override_tag"),
        );
        let cfg_expr = config_expr(json_str(row, "policy"), json_str(row, "default_locale"));
        let want_outcome = json_str(row, "outcome");
        let want_source = json_str(row, "source");
        let want_match = json_str(row, "match_kind");
        let want_status = json_int(row, "status");
        let want_selected = json_str(row, "selected");
        let want_quality = json_int(row, "quality");
        let want_steps = json_int(row, "truncation_steps");
        let want_vary = json_bool(row, "vary_accept_language");
        let want_priv = json_bool(row, "is_personalized");
        let want_err = json_opt_str(row, "error").unwrap_or("none");

        let mut limit_overrides = String::new();
        if let Some(mr) = json_opt_int(row, "max_ranges") {
            limit_overrides.push_str(&format!("        cfg.limits.max_ranges = {mr}\n"));
        }
        if let Some(mb) = json_opt_int(row, "max_header_bytes") {
            limit_overrides.push_str(&format!("        cfg.limits.max_header_bytes = {mb}\n"));
        }

        code.push_str(&format!(
            "    {{\n        let hdr_vals: Slice[Str] = {headers_lit}\n        let sup: Slice[Str] = {supported_lit}\n        let mut cfg = {cfg_expr}\n{limit_overrides}        let sel = match i18n_http::select_language_pure(hdr_vals, {ov_expr}, sup, cfg) {{\n            Ok(s) => s,\n            Err(_) => return 20,\n        }}\n        let got_out = i18n_http::outcome_name(sel.outcome)\n        let got_src = i18n_http::source_name(sel.source)\n        let got_mk = i18n_http::match_kind_name(sel.match_kind)\n        let got_err = match sel.parse_error {{\n            Some(e) => i18n_http::error_name(e),\n            None => \"none\",\n        }}\n        if got_out != {want_outcome:?} {{ return 21 }}\n        if got_src != {want_source:?} {{ return 22 }}\n        if got_mk != {want_match:?} {{ return 23 }}\n        if (sel.suggested_status as i64) != {want_status} {{ return 24 }}\n        if sel.selected_tag != {want_selected:?} {{ return 25 }}\n        if (sel.matched_quality as i64) != {want_quality} {{ return 26 }}\n        if sel.truncation_steps != {want_steps} {{ return 27 }}\n        if sel.cache.vary_accept_language != {want_vary} {{ return 28 }}\n        if sel.cache.is_personalized != {want_priv} {{ return 29 }}\n        if got_err != {want_err:?} {{ return 30 }}\n        println({name:?})\n        println(got_out)\n        println(sel.selected_tag)\n        println(sel.suggested_status as i64)\n        checked += 1\n    }}\n"
        ));
        expected_stdout.push_str(&format!(
            "{name}\n{want_outcome}\n{want_selected}\n{want_status}\n"
        ));
    }

    let total_cases =
        json_arr(&root, "qvalue_cases").len() + json_arr(&root, "negotiation_cases").len();
    code.push_str("    println(checked)\n    0\n}\n");
    expected_stdout.push_str(&format!("{total_cases}\n"));

    let dir = NativeScratch::create().expect("scratch dir");
    let file = dir.join("accept_language_pure_vectors.tr");
    fs::write(&file, &code).expect("write generated pure vector runner");

    let cranelift_out = run_native(&file, &["--backend", "cranelift"]);
    assert_eq!(cranelift_out, expected_stdout, "cranelift mismatch");

    let llvm_out = run_native(&file, &["--release"]);
    assert_eq!(llvm_out, expected_stdout, "llvm release mismatch");

    // Live freestanding WebAssembly execution proves identical native and host/Wasm decisions.
    let wasm_target = TargetProfile::WASM32_UNKNOWN;
    if wasm_support::available(wasm_target) {
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .args(["run", "--target", wasm_target.triple, "--json"])
            .arg(&file)
            .output()
            .expect("run freestanding wasm vectors");
        assert!(
            out.status.success(),
            "wasm status={} stdout={} stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let json = parse_json(&String::from_utf8_lossy(&out.stdout)).expect("valid wasm json");
        assert_eq!(
            json_obj_get(&json, "exit_code"),
            Some(&JsonVal::Int(0)),
            "wasm exit_code"
        );
        assert_eq!(
            json_obj_get(&json, "stdout"),
            Some(&JsonVal::Str(cranelift_out)),
            "wasm stdout must match native decision output byte-for-byte"
        );
    }
}

#[test]
fn full_http_headers_redaction_and_vary_fixtures_pass() {
    let fixture_text = include_str!("fixtures/i18n/accept-language-v1-vectors.json");
    let root = parse_json(fixture_text).expect("parse accept-language-v1-vectors.json");

    let mut code = String::from(
        "use std::http\nuse std::i18n::http as i18n_http\nuse std::str\n\nfn main() -> i64 ! IO {\n    pool p = StackPool::fixed(131072)\n    let mut checked = 0\n",
    );

    // Verify all negotiation cases through `http::Headers` + `negotiate_headers` + `format_redacted_summary`.
    for row in json_arr(&root, "negotiation_cases") {
        let headers_arr = json_arr(row, "headers");
        let supported_lit = format_str_slice(json_arr(row, "supported"));
        let ov_expr = override_expr(
            json_str(row, "override_kind"),
            json_str(row, "override_tag"),
        );
        let cfg_expr = config_expr(json_str(row, "policy"), json_str(row, "default_locale"));
        let want_outcome = json_str(row, "outcome");
        let want_selected = json_str(row, "selected");
        let want_status = json_int(row, "status");

        let mut append_stmts = String::new();
        for (idx, hval) in headers_arr.iter().enumerate() {
            let s = match hval {
                JsonVal::Str(s) => s.as_str(),
                _ => panic!("expected header string"),
            };
            let hname = if idx % 2 == 0 {
                "Accept-Language"
            } else {
                "accept-language"
            };
            append_stmts.push_str(&format!(
                "        match hdrs.append({hname:?}, {s:?}) {{ Ok(_) => {{}}, Err(_) => return 10 }}\n"
            ));
        }

        let mut limit_overrides = String::new();
        if let Some(mr) = json_opt_int(row, "max_ranges") {
            limit_overrides.push_str(&format!("        cfg.limits.max_ranges = {mr}\n"));
        }
        if let Some(mb) = json_opt_int(row, "max_header_bytes") {
            limit_overrides.push_str(&format!("        cfg.limits.max_header_bytes = {mb}\n"));
        }

        code.push_str(&format!(
            "    {{\n        let mut hdrs = match http::headers(mut p, 16) {{ Ok(h) => h, Err(_) => return 9 }}\n{append_stmts}        let sup: Slice[Str] = {supported_lit}\n        let mut cfg = {cfg_expr}\n{limit_overrides}        let decision = match i18n_http::negotiate_headers(mut p, hdrs, {ov_expr}, sup, cfg) {{\n            Ok(d) => d,\n            Err(_) => return 11,\n        }}\n        if i18n_http::outcome_name(decision.outcome) != {want_outcome:?} {{ return 12 }}\n        if decision.content_language != {want_selected:?} {{ return 13 }}\n        if (decision.suggested_status as i64) != {want_status} {{ return 14 }}\n        let summary = match i18n_http::format_redacted_summary(mut p, decision) {{ Ok(s) => s, Err(_) => return 15 }}\n        if str::contains(summary, \"q=\") == false {{ return 16 }}\n        // Privacy redaction check: raw client preferences must never appear in redacted summary.\n        if str::contains(summary, \"ja-JP\") || str::contains(summary, \"en_US\") || str::contains(summary, \"level=1\") || str::contains(summary, \"1.001\") {{ return 17 }}\n        checked += 1\n    }}\n"
        ));
    }

    // Verify all Vary merging cases.
    for row in json_arr(&root, "vary_and_cache_cases") {
        let existing = json_str(row, "existing_vary");
        let merged = json_str(row, "merged_vary");
        code.push_str(&format!(
            "    {{\n        let got = match i18n_http::merge_vary_value(mut p, {existing:?}, \"Accept-Language\") {{ Ok(s) => s, Err(_) => return 40 }}\n        if got != {merged:?} {{ return 41 }}\n        checked += 1\n    }}\n"
        ));
    }

    let expected_total =
        json_arr(&root, "negotiation_cases").len() + json_arr(&root, "vary_and_cache_cases").len();
    code.push_str("    println(checked)\n    0\n}\n");

    let dir = NativeScratch::create().expect("scratch dir");
    let file = dir.join("accept_language_http_vectors.tr");
    fs::write(&file, &code).expect("write http vector runner");

    let expected_out = format!("{expected_total}\n");
    for flags in [&["--backend", "cranelift"][..], &["--release"][..]] {
        assert_eq!(run_native(&file, flags), expected_out, "flags={flags:?}");
    }

    for target in [TargetProfile::WASM32_UNKNOWN, TargetProfile::WASM32_WASIP1] {
        if wasm_support::available(target) && wasm_support::runtime_available(target) {
            let out = Command::new(env!("CARGO_BIN_EXE_trout"))
                .args(["run", "--target", target.triple, "--json"])
                .arg(&file)
                .output()
                .expect("run wasm http vectors");
            assert!(out.status.success(), "{out:?}");
            let json = parse_json(&String::from_utf8_lossy(&out.stdout)).expect("valid json");
            assert_eq!(
                json_obj_get(&json, "stdout"),
                Some(&JsonVal::Str(expected_out.clone()))
            );
        } else if wasm_support::has_wasm_clang() {
            let obj = dir.join(format!("http_vectors_{}.o", target.triple));
            let out = Command::new(env!("CARGO_BIN_EXE_trout"))
                .args(["build", "--target", target.triple, "-o"])
                .arg(&obj)
                .arg(&file)
                .output()
                .expect("compile wasm object");
            assert!(
                out.status.success(),
                "target={} stderr={}",
                target.triple,
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}

#[test]
fn shared_http_cache_alternates_two_languages_without_leakage_and_preserves_vary_and_privacy() {
    let program = r#"use std::http
use std::i18n::http as i18n_http
use std::str

struct CacheEntry {
    target: Str,
    req_accept_lang: Str,
    req_accept_enc: Str,
    vary_header: Str,
    content_language: Str,
    cache_control: Str,
    body: Str,
}

fn header_or_empty(hdrs: http::Headers, name: Str) -> Str {
    match hdrs.get(name) {
        Some(v) => v,
        None => "",
    }
}

fn header_mentions_token(val: Str, token: Str) -> bool {
    let mut pos = 0
    while pos <= val.len {
        let mut end = pos
        while end < val.len && core::octet(val, end) != 44 {
            end += 1
        }
        let mut lo = pos
        let mut hi = end
        while lo < hi && (core::octet(val, lo) == 32 || core::octet(val, lo) == 9) {
            lo += 1
        }
        while hi > lo && (core::octet(val, hi - 1) == 32 || core::octet(val, hi - 1) == 9) {
            hi -= 1
        }
        let seg = match core::view(val, lo, hi) {
            Some(s) => s,
            None => "",
        }
        if str::eq_ignore_ascii_case(seg, token) {
            return true
        }
        pos = end + 1
    }
    false
}

fn is_cacheable_in_shared_cache(vary: Str, cc: Str) -> bool {
    if vary == "*" || header_mentions_token(vary, "*") {
        return false
    }
    if header_mentions_token(cc, "private") || header_mentions_token(cc, "no-store") {
        return false
    }
    true
}

fn cache_entry_matches(entry: CacheEntry, target: Str, req_lang: Str, req_enc: Str) -> bool {
    if entry.target != target {
        return false
    }
    if entry.vary_header == "*" {
        return false
    }
    if header_mentions_token(entry.vary_header, "Accept-Language") && entry.req_accept_lang != req_lang {
        return false
    }
    if header_mentions_token(entry.vary_header, "Accept-Encoding") && entry.req_accept_enc != req_enc {
        return false
    }
    true
}

fn render_origin(mut p: @stack, http_req: http::Request, user_override: i18n_http::LocaleOverride, existing_vary: Str, existing_cc: Str) -> Result[http::Response, i18n_http::NegotiationError] @p ! Alloc(p) {
    let supported: Slice[Str] = ["en-US", "fr-FR", "ar-EG"]
    let cfg = i18n_http::default_negotiation_config("en-US")
    let decision = i18n_http::negotiate_request(mut p, http_req, user_override, supported, cfg)?
    let body = if decision.content_language == "fr-FR" {
        "Bonjour"
    } else if decision.content_language == "ar-EG" {
        "Marhaba"
    } else {
        "Hello"
    }
    let status = match http::status_code(decision.suggested_status) {
        Ok(sc) => sc,
        Err(e) => return Err(i18n_http::HttpFailure(e)),
    }
    let mut resp = match http::response_text(mut p, status, body) {
        Ok(r) => r,
        Err(e) => return Err(i18n_http::HttpFailure(e)),
    }
    let mut hdrs = resp.headers
    if existing_vary.len > 0 {
        match hdrs.set("Vary", existing_vary) {
            Ok(_) => {},
            Err(e) => return Err(i18n_http::HttpFailure(e)),
        }
    }
    if existing_cc.len > 0 {
        match hdrs.set("Cache-Control", existing_cc) {
            Ok(_) => {},
            Err(e) => return Err(i18n_http::HttpFailure(e)),
        }
    }
    let _ = i18n_http::apply_response_headers(mut p, mut hdrs, decision)?
    Ok(http::Response { version: resp.version, status: resp.status, reason: resp.reason, headers: hdrs, body: resp.body })
}

fn copy_bytes_to_str(mut p: @stack, src: Bytes) -> Result[Str, i64] @p ! Alloc(p) {
    if src.len == 0 {
        return Ok("")
    }
    let mut dst = match Bytes::try_alloc(mut p, src.len, 0) {
        Ok(b) => b,
        Err(_) => return Err(6),
    }
    for i in 0..src.len {
        dst[i] = core::octet(src, i) as u8
    }
    match Bytes::into_str_prefix(move dst, src.len) {
        Ok(s) => Ok(s),
        Err(_) => Err(6),
    }
}

fn send_through_cache(mut p: @stack, mut cache: Slice[CacheEntry], mut cache_len: i64, mut origin_hits: i64, raw_req: Str, user_override: i18n_http::LocaleOverride, existing_vary: Str, existing_cc: Str) -> Result[(Str, Str, Str, Str, bool), i64] @p ! Alloc(p) {
    let raw_bytes = match Bytes::from_str(mut p, raw_req) {
        Ok(b) => b,
        Err(_) => return Err(1),
    }
    let (http_req, _) = match http::parse_request(mut p, raw_bytes, http::default_limits()) {
        Ok(r) => r,
        Err(_) => return Err(2),
    }
    let req_lang = header_or_empty(http_req.headers, "Accept-Language")
    let req_enc = header_or_empty(http_req.headers, "Accept-Encoding")
    // Check shared cache first.
    for i in 0..cache_len {
        match core::get(cache, i) {
            Some(entry) => {
                if cache_entry_matches(entry, http_req.target, req_lang, req_enc) {
                    return Ok((entry.content_language, entry.vary_header, entry.cache_control, entry.body, true))
                }
            },
            None => {},
        }
    }
    // Cache miss: call origin, serialize to HTTP/1.1 wire bytes, and parse back to verify wire fidelity.
    origin_hits += 1
    let resp = match render_origin(mut p, http_req, user_override, existing_vary, existing_cc) {
        Ok(r) => r,
        Err(_) => return Err(3),
    }
    let wire = match http::serialize_response(mut p, resp) {
        Ok(w) => w,
        Err(_) => return Err(4),
    }
    let (parsed_resp, _) = match http::parse_response(mut p, wire, http::Get, http::default_limits()) {
        Ok(r) => r,
        Err(_) => return Err(5),
    }
    let cl = header_or_empty(parsed_resp.headers, "Content-Language")
    let vary = header_or_empty(parsed_resp.headers, "Vary")
    let cc = header_or_empty(parsed_resp.headers, "Cache-Control")
    let body_str = copy_bytes_to_str(mut p, parsed_resp.body)?
    if is_cacheable_in_shared_cache(vary, cc) && cache_len < cache.len {
        let entry = CacheEntry {
            target: http_req.target,
            req_accept_lang: req_lang,
            req_accept_enc: req_enc,
            vary_header: vary,
            content_language: cl,
            cache_control: cc,
            body: body_str,
        }
        let _ = core::set(mut cache, cache_len, entry)
        cache_len += 1
    }
    Ok((cl, vary, cc, body_str, false))
}

fn main() -> i64 ! IO {
    pool p = StackPool::fixed(131072)
    let blank = CacheEntry { target: "", req_accept_lang: "", req_accept_enc: "", vary_header: "", content_language: "", cache_control: "", body: "" }
    let mut cache = match p.try_alloc_slice[CacheEntry](16, blank) {
        Ok(s) => s,
        Err(_) => return 10,
    }
    let mut cache_len = 0
    let mut origin_hits = 0

    let req_fr_gzip = "GET /docs/welcome HTTP/1.1\r\nHost: example.test\r\nAccept-Language: fr-FR, en-US;q=0.5\r\nAccept-Encoding: gzip\r\n\r\n"
    let req_ar_gzip = "GET /docs/welcome HTTP/1.1\r\nHost: example.test\r\nAccept-Language: ar-EG;q=0.9, en-US;q=0.5\r\nAccept-Encoding: gzip\r\n\r\n"
    let req_fr_br = "GET /docs/welcome HTTP/1.1\r\nHost: example.test\r\nAccept-Language: fr-FR, en-US;q=0.5\r\nAccept-Encoding: br\r\n\r\n"

    // 1. First request (fr-FR, gzip): cache miss, stored with merged Vary: Accept-Encoding, Accept-Language.
    let (cl1, v1, _, b1, hit1) = match send_through_cache(mut p, mut cache, mut cache_len, mut origin_hits, req_fr_gzip, i18n_http::OverrideNone, "Accept-Encoding", "public, max-age=60") {
        Ok(v) => v,
        Err(e) => return 20 + e,
    }
    if hit1 || cl1 != "fr-FR" || v1 != "Accept-Encoding, Accept-Language" || b1 != "Bonjour" || origin_hits != 1 { return 31 }

    // 2. Alternate language on same URL (ar-EG, gzip): must MISS cache and serve Arabic without leakage!
    let (cl2, v2, _, b2, hit2) = match send_through_cache(mut p, mut cache, mut cache_len, mut origin_hits, req_ar_gzip, i18n_http::OverrideNone, "Accept-Encoding", "public, max-age=60") {
        Ok(v) => v,
        Err(e) => return 40 + e,
    }
    if hit2 || cl2 != "ar-EG" || v2 != "Accept-Encoding, Accept-Language" || b2 != "Marhaba" || origin_hits != 2 { return 32 }

    // 3. Repeat fr-FR, gzip: cache HIT serving French without calling origin.
    let (cl3, v3, _, b3, hit3) = match send_through_cache(mut p, mut cache, mut cache_len, mut origin_hits, req_fr_gzip, i18n_http::OverrideNone, "Accept-Encoding", "public, max-age=60") {
        Ok(v) => v,
        Err(e) => return 50 + e,
    }
    if !hit3 || cl3 != "fr-FR" || v3 != "Accept-Encoding, Accept-Language" || b3 != "Bonjour" || origin_hits != 2 { return 33 }

    // 4. Repeat ar-EG, gzip: cache HIT serving Arabic without leakage.
    let (cl4, v4, _, b4, hit4) = match send_through_cache(mut p, mut cache, mut cache_len, mut origin_hits, req_ar_gzip, i18n_http::OverrideNone, "Accept-Encoding", "public, max-age=60") {
        Ok(v) => v,
        Err(e) => return 60 + e,
    }
    if !hit4 || cl4 != "ar-EG" || v4 != "Accept-Encoding, Accept-Language" || b4 != "Marhaba" || origin_hits != 2 { return 34 }

    // 5. Same URL + fr-FR but Accept-Encoding: br: must MISS because Accept-Encoding survived in Vary!
    let (cl5, v5, _, b5, hit5) = match send_through_cache(mut p, mut cache, mut cache_len, mut origin_hits, req_fr_br, i18n_http::OverrideNone, "Accept-Encoding", "public, max-age=60") {
        Ok(v) => v,
        Err(e) => return 70 + e,
    }
    if hit5 || cl5 != "fr-FR" || v5 != "Accept-Encoding, Accept-Language" || b5 != "Bonjour" || origin_hits != 3 { return 35 }

    // 6. Endpoint with Vary: * must keep Vary: * intact and never cache in shared cache.
    let req_dyn = "GET /dynamic HTTP/1.1\r\nHost: example.test\r\nAccept-Language: fr-FR\r\n\r\n"
    let (cl6, v6, _, b6, hit6) = match send_through_cache(mut p, mut cache, mut cache_len, mut origin_hits, req_dyn, i18n_http::OverrideNone, "*", "public, max-age=60") {
        Ok(v) => v,
        Err(e) => return 80 + e,
    }
    if hit6 || cl6 != "fr-FR" || v6 != "*" || b6 != "Bonjour" || origin_hits != 4 { return 36 }
    let (_, v6b, _, _, hit6b) = match send_through_cache(mut p, mut cache, mut cache_len, mut origin_hits, req_dyn, i18n_http::OverrideNone, "*", "public, max-age=60") {
        Ok(v) => v,
        Err(e) => return 85 + e,
    }
    if hit6b || v6b != "*" || origin_hits != 5 { return 37 }

    // 7. Personalized user preference must enforce Cache-Control: private (stripping public/s-maxage)
    //    and never be cached publicly for a subsequent anonymous visitor on the same URL.
    let req_acct = "GET /account HTTP/1.1\r\nHost: example.test\r\nAccept-Language: fr-FR\r\n\r\n"
    let (cl7, v7, cc7, b7, hit7) = match send_through_cache(mut p, mut cache, mut cache_len, mut origin_hits, req_acct, i18n_http::OverrideUser("ar-EG"), "", "public, s-maxage=300, max-age=60") {
        Ok(v) => v,
        Err(e) => return 90 + e,
    }
    if hit7 || cl7 != "ar-EG" || v7 != "" || cc7 != "private, max-age=60" || b7 != "Marhaba" || origin_hits != 6 { return 38 }
    let (cl8, v8, _, b8, hit8) = match send_through_cache(mut p, mut cache, mut cache_len, mut origin_hits, req_acct, i18n_http::OverrideNone, "Accept-Encoding", "public, max-age=60") {
        Ok(v) => v,
        Err(e) => return 95 + e,
    }
    if hit8 || cl8 != "fr-FR" || v8 != "Accept-Encoding, Accept-Language" || b8 != "Bonjour" || origin_hits != 7 { return 39 }

    println("cache_ok")
    println(origin_hits)
    0
}
"#;
    let dir = NativeScratch::create().expect("scratch dir");
    let file = dir.join("http_cache_i18n.tr");
    fs::write(&file, program).expect("write cache integration test");

    for flags in [&["--backend", "cranelift"][..], &["--release"][..]] {
        let out = run_native(&file, flags);
        assert_eq!(out, "cache_ok\n7\n", "flags={flags:?}");
    }
}

#[test]
fn disabled_negotiation_keeps_http_hot_path_isolated_with_zero_i18n_symbols() {
    // 1. Source invariant: std/http.tr must not import or reference std::i18n.
    let http_src = fs::read_to_string(repo_root().join("std/http.tr")).expect("read std/http.tr");
    assert!(
        !http_src.contains("std::i18n"),
        "std/http.tr must not import std::i18n on the default request parser hot path"
    );

    // 2. Compiled IR invariant: a standard HTTP parse/serialize program without i18n
    //    must retain zero std__i18n__ symbols and add no extra allocation or effect.
    let dir = NativeScratch::create().expect("scratch dir");
    let file = dir.join("plain_http_control.tr");
    fs::write(
        &file,
        r#"use std::http

fn main() -> i64 ! IO {
    pool p = StackPool::fixed(16384)
    let raw = match Bytes::from_str(mut p, "GET /health HTTP/1.1\r\nHost: example.test\r\nAccept-Language: fr-FR, en-US;q=0.5\r\n\r\n") {
        Ok(b) => b,
        Err(_) => return 1,
    }
    let (http_req, _) = match http::parse_request(mut p, raw, http::default_limits()) {
        Ok(r) => r,
        Err(_) => return 2,
    }
    let resp = match http::response_text(mut p, http::status_ok(), "ok") {
        Ok(r) => r,
        Err(_) => return 3,
    }
    let wire = match http::serialize_response(mut p, resp) {
        Ok(w) => w,
        Err(_) => return 4,
    }
    println(http_req.target)
    println(wire.len > 0)
    0
}
"#,
    )
    .expect("write plain http control");

    let ir_out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["build", "--emit-ir"])
        .arg(&file)
        .output()
        .expect("emit ir for plain http control");
    assert!(
        ir_out.status.success(),
        "emit-ir failed: {}",
        String::from_utf8_lossy(&ir_out.stderr)
    );
    let ir_text = String::from_utf8_lossy(&ir_out.stdout);
    assert!(
        !ir_text.contains("std__i18n__"),
        "disabled negotiation leaked std__i18n__ symbols into plain std::http program"
    );

    let run_out = run_native(&file, &["--backend", "cranelift"]);
    assert_eq!(run_out, "/health\n1\n");
}
