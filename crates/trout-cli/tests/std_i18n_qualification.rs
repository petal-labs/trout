//! Cumulative portable i18n qualification tests (#300 / #292):
//! - Runs Unicode normalization (`std::unicode::norm`), grapheme counting (`std::unicode`),
//!   HTTP negotiation (`std::i18n::http`), compiled typed catalogs (`std::i18n::catalog`),
//!   and SSR/hydration (`std::i18n::web`) together in one end-to-end pipeline.
//! - Verifies offline CI catches missing catalog entries (`I18N005`), stale Unicode fixtures,
//!   wrong locale selection, and hydration drift.
//! - Verifies all 8 multilingual rendering regression fixtures against `std::unicode`
//!   (NFC/NFD + UAX #29 grapheme counts) and `web/trout-i18n-intl.mjs` grapheme caret,
//!   selection, IME composition, and locale-aware Japanese line-wrapping helpers.
//! - Verifies cross-provider fixture schemas for `#294` and zero retention in unrelated builds.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};
use trout_core::JsonVal;
use trout_llvm::NativeScratch;
use trout_lsp::json_rpc::{json_obj_get, parse_json};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn file_url(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    if s.starts_with('/') {
        format!("file://{s}")
    } else {
        format!("file:///{s}")
    }
}

fn json_str<'a>(obj: &'a JsonVal, key: &str) -> &'a str {
    match json_obj_get(obj, key) {
        Some(JsonVal::Str(s)) => s.as_str(),
        other => panic!("expected string for {key:?}, got {other:?}"),
    }
}

fn json_int(obj: &JsonVal, key: &str) -> i64 {
    match json_obj_get(obj, key) {
        Some(JsonVal::Int(n)) => i64::try_from(*n).expect("i64"),
        other => panic!("expected int for {key:?}, got {other:?}"),
    }
}

fn json_arr<'a>(obj: &'a JsonVal, key: &str) -> &'a [JsonVal] {
    match json_obj_get(obj, key) {
        Some(JsonVal::Array(xs)) => xs.as_slice(),
        other => panic!("expected array for {key:?}, got {other:?}"),
    }
}

fn escape_trout_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_ascii() && !c.is_ascii_control() => out.push(c),
            c => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
        }
    }
    out.push('"');
    out
}

#[test]
fn cumulative_full_pipeline_sample_passes_verify_cranelift_and_llvm() {
    let root = repo_root();
    let sample = root.join("examples/runnable/i18n_full_pipeline.tr");

    for args in [
        vec!["fmt", "--check"],
        vec!["verify", "--strict"],
        vec!["test", "--backend", "cranelift"],
        vec!["test", "--release"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .args(&args)
            .arg(&sample)
            .output()
            .expect("run trout command on i18n_full_pipeline.tr");
        assert!(
            out.status.success(),
            "args={args:?} stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    for flags in [
        vec!["run", "--backend", "cranelift"],
        vec!["run", "--release"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .args(&flags)
            .arg(&sample)
            .output()
            .expect("run i18n_full_pipeline.tr");
        assert!(
            out.status.success(),
            "flags={flags:?} stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let html = String::from_utf8_lossy(&out.stdout);
        assert!(
            html.contains("<html lang=\"fr-FR\" dir=\"ltr\">"),
            "html={html}"
        );
        // Decomposed "Cafe\u{0301}" normalized to NFC "Café" and HTML-escaped "& <Co>".
        assert!(
            html.contains("Camille Caf\u{00e9} &amp; &lt;Co&gt;"),
            "html={html}"
        );
        assert!(html.contains("1 234,50 EUR"), "html={html}");
        assert!(html.contains("9007199254740995"), "html={html}");
    }
}

#[test]
fn multilingual_rendering_fixtures_match_trout_unicode_normalization_and_graphemes() {
    let root = repo_root();
    let vectors_path = root.join("crates/trout-cli/tests/fixtures/i18n/rendering-v1-vectors.json");
    let raw = fs::read_to_string(&vectors_path).expect("read rendering-v1-vectors.json");
    let doc = parse_json(&raw).expect("parse rendering-v1-vectors.json");
    assert_eq!(json_str(&doc, "schema"), "trout.i18n.rendering.vectors.v1");
    assert_eq!(json_str(&doc, "unicode_version"), "17.0.0");

    let cases = json_arr(&doc, "cases");
    assert_eq!(cases.len(), 8);

    // Generate a pure-Trout verifier that checks std::unicode::nfc, std::unicode::nfd,
    // and std::unicode::grapheme_count on every single rendering fixture case.
    let mut checks = String::new();
    for case in cases {
        let text = escape_trout_str(json_str(case, "text"));
        let nfc = escape_trout_str(json_str(case, "nfc_text"));
        let nfd = escape_trout_str(json_str(case, "nfd_text"));
        let graphemes = json_int(case, "expected_graphemes");
        checks.push_str(&format!(
            "    assert_eq(unicode::grapheme_count({text}), {graphemes})\n\
             \x20   assert_eq(match unicode::nfc(mut out, mut scratch, {text}) {{ Ok(s) => s, Err(_) => \"\" }}, {nfc})\n\
             \x20   assert_eq(match unicode::nfd(mut out, mut scratch, {text}) {{ Ok(s) => s, Err(_) => \"\" }}, {nfd})\n"
        ));
    }

    let scratch = NativeScratch::create().expect("scratch");
    let prog = scratch.join("check_rendering_unicode.tr");
    fs::write(
        &prog,
        format!(
            "use std::unicode\n\n\
             @test\n\
             fn rendering_fixtures_unicode_parity() {{\n\
             \x20   pool out = StackPool::fixed(16384)\n\
             \x20   pool scratch = StackPool::fixed(4096)\n\
             \x20   assert_eq(unicode::version(), \"17.0.0\")\n\
             {checks}\
             }}\n"
        ),
    )
    .expect("write rendering unicode test");

    for args in [
        vec!["test", "--backend", "cranelift"],
        vec!["test", "--release"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .args(&args)
            .arg(&prog)
            .output()
            .expect("run unicode rendering fixture test");
        assert!(
            out.status.success(),
            "args={args:?} stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn offline_ci_qualification_gate_and_adapter_grapheme_editing_pass() {
    let root = repo_root();

    // 1. Run the offline CI qualification gate (missing catalog check, stale Unicode check,
    //    no-use dead-strip, cross-provider fixture schemas for #294, hydration drift, and
    //    live Chrome pinned-font rendering verification when Chrome is installed).
    let py_out = Command::new("python3")
        .arg(root.join("ci/check_i18n_qualification.py"))
        .env("TROUT_BIN", env!("CARGO_BIN_EXE_trout"))
        .output()
        .expect("run ci/check_i18n_qualification.py");
    assert!(
        py_out.status.success(),
        "ci/check_i18n_qualification.py failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&py_out.stdout),
        String::from_utf8_lossy(&py_out.stderr)
    );

    // 2. Verify adapter grapheme caret movement, selection clamping, IME composition,
    //    and unspaced Japanese locale-aware line wrapping in Node.js.
    let node_ok = Command::new("node")
        .arg("-v")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !node_ok {
        return;
    }

    let scratch = NativeScratch::create().expect("scratch");
    let script_path = scratch.join("check_adapter_editing.mjs");
    let adapter_url = file_url(&root.join("web/trout-i18n-intl.mjs"));
    let vectors_path = root.join("crates/trout-cli/tests/fixtures/i18n/rendering-v1-vectors.json");

    let script = format!(
        r#"
import assert from "node:assert/strict";
import {{ readFile }} from "node:fs/promises";
import {{
  clampSelectionToGraphemes,
  graphemeBoundaries,
  moveCaretByGrapheme,
  segmentGraphemes,
  snapOffsetToGrapheme,
  wrapTextLocaleAware,
}} from {adapter_url:?};

const doc = JSON.parse(await readFile({vectors_path:?}, "utf8"));
for (const c of doc.cases) {{
  const clusters = segmentGraphemes(c.locale, c.text);
  assert.equal(clusters.length, c.expected_graphemes, `grapheme count for ${{c.id}}`);
  const bounds = graphemeBoundaries(c.locale, c.text);
  assert.equal(bounds[0], 0);
  assert.equal(bounds[bounds.length - 1], c.text.length);

  // Forward caret step across entire string hits every grapheme boundary cleanly.
  let pos = 0;
  for (let i = 0; i < clusters.length; i++) {{
    pos = moveCaretByGrapheme(c.locale, c.text, pos, 1);
    assert.equal(pos, bounds[i + 1]);
  }}
  // Backward caret step returns cleanly to previous grapheme boundary.
  assert.equal(moveCaretByGrapheme(c.locale, c.text, c.text.length, -1), bounds[bounds.length - 2]);

  if (c.caret_probe_mid_cluster_utf16 !== undefined) {{
    const mid = c.caret_probe_mid_cluster_utf16;
    assert.ok(!bounds.includes(mid), `mid-cluster probe for ${{c.id}} must fall inside a cluster`);
    const snapped = snapOffsetToGrapheme(c.locale, c.text, mid, "floor");
    assert.ok(bounds.includes(snapped));
    const sel = clampSelectionToGraphemes(c.locale, c.text, mid, mid);
    assert.ok(bounds.includes(sel.start) && bounds.includes(sel.end));
  }}

  if (c.expect_wraps) {{
    // Approximate fixed CJK width (24px per glyph) to verify unspaced Japanese wraps cleanly.
    const widthOf = (s) => segmentGraphemes(c.locale, s).length * 24;
    const lines = wrapTextLocaleAware(c.locale, c.text, widthOf, c.max_width_px);
    assert.ok(lines.length >= c.min_expected_lines, `expected wrap for ${{c.id}}, got ${{lines.length}}`);
    for (const line of lines) {{
      assert.ok(widthOf(line) <= c.max_width_px + 0.01, `line overflow: ${{line}}`);
    }}
    assert.equal(lines.join(""), c.text);
  }}
}}
console.log("ADAPTER_EDITING_OK");
"#,
        adapter_url = adapter_url,
        vectors_path = vectors_path.display().to_string(),
    );

    fs::write(&script_path, script).expect("write adapter editing test");
    let out = Command::new("node")
        .arg(&script_path)
        .output()
        .expect("run adapter editing test");
    assert!(
        out.status.success(),
        "adapter editing test failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("ADAPTER_EDITING_OK"));
}
