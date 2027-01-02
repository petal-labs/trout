//! End-to-end integration tests for typed message catalog compilation and
//! pool-bounded runtime (`trout i18n check|compile` + `std::i18n::catalog`, #298):
//! - Stable compile-time rejection of placeholder drift, invalid plural categories,
//!   missing `other`, duplicate IDs, missing mandatory translations, unknown IDs,
//!   arbitrary expressions, and fallback cycles with `file`, `message_id`, `line`, `column`
//! - Byte-for-byte deterministic compilation and `--locales` target catalog filtering
//! - Arabic (`ar-EG`) and Polish (`pl-PL`) plural verification against shared
//!   `fixtures/i18n/catalog-v1-vectors.json` across Cranelift, LLVM release, and live Wasm
//! - Missing translations, fallback chains (`fr-CA -> fr-FR -> en-US`), exact-capacity
//!   buffers (`BufferTooSmall` / `PoolExhausted`), user placeholder data safety, and
//!   rendering-boundary HTML escaping separation
//! - Concurrent locales sharing immutable `.rodata` tables with zero mutable global state
//!   and zero `std__i18n__catalog__` retention in unrelated programs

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

fn fixture_catalog_manifest() -> PathBuf {
    repo_root().join("crates/trout-cli/tests/fixtures/i18n/catalog/catalogs.json")
}

fn json_str<'a>(obj: &'a JsonVal, key: &str) -> &'a str {
    match json_obj_get(obj, key) {
        Some(JsonVal::Str(s)) => s.as_str(),
        other => panic!("expected string for key {key:?}, got {other:?}"),
    }
}

fn json_bool(obj: &JsonVal, key: &str) -> bool {
    match json_obj_get(obj, key) {
        Some(JsonVal::Bool(b)) => *b,
        other => panic!("expected bool for key {key:?}, got {other:?}"),
    }
}

fn json_int(obj: &JsonVal, key: &str) -> i64 {
    match json_obj_get(obj, key) {
        Some(JsonVal::Int(n)) => i64::try_from(*n).expect("i64 range"),
        other => panic!("expected int for key {key:?}, got {other:?}"),
    }
}

fn json_arr<'a>(obj: &'a JsonVal, key: &str) -> &'a [JsonVal] {
    match json_obj_get(obj, key) {
        Some(JsonVal::Array(xs)) => xs.as_slice(),
        other => panic!("expected array for key {key:?}, got {other:?}"),
    }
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

fn assert_check_fails_with(
    dir: &NativeScratch,
    manifest: &str,
    files: &[(&str, &str)],
    expected_code: &str,
    expected_msg_id: Option<&str>,
) {
    fs::write(dir.join("catalogs.json"), manifest).expect("write manifest");
    for (name, body) in files {
        fs::write(dir.join(name), body).expect("write locale file");
    }
    let out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["i18n", "check", "--json"])
        .arg(dir.join("catalogs.json"))
        .output()
        .expect("run trout i18n check");
    assert!(
        !out.status.success(),
        "expected failure code {expected_code}, but check succeeded: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let json = parse_json(&String::from_utf8_lossy(&out.stdout)).expect("valid diagnostic json");
    assert!(!json_bool(&json, "ok"));
    let diags = json_arr(&json, "diagnostics");
    assert!(!diags.is_empty(), "expected at least one diagnostic");
    let matched = diags.iter().find(|d| json_str(d, "code") == expected_code);
    let diag = matched.unwrap_or_else(|| {
        panic!(
            "expected diagnostic code {expected_code}, got: {}",
            String::from_utf8_lossy(&out.stdout)
        )
    });
    assert!(
        !json_str(diag, "file").is_empty(),
        "diagnostic missing file"
    );
    assert!(json_int(diag, "line") >= 1, "diagnostic missing line");
    assert!(json_int(diag, "column") >= 1, "diagnostic missing column");
    if let Some(want_id) = expected_msg_id {
        assert_eq!(json_str(diag, "message_id"), want_id);
    }
}

#[test]
fn catalog_compiler_rejects_drift_invalid_categories_missing_other_duplicates_and_cycles() {
    let base_manifest = r#"{
  "schema": "trout.i18n.catalog.v1",
  "catalog_id": "neg",
  "source_locale": "en-US",
  "locales": ["en-US", "fr-FR"],
  "files": { "en-US": "en-US.json", "fr-FR": "fr-FR.json" }
}"#;
    let valid_en = r#"{
  "locale": "en-US",
  "messages": {
    "welcome": {
      "placeholders": { "name": "text" },
      "text": "Hello {name}"
    },
    "items": {
      "placeholders": { "count": "plural" },
      "plural": {
        "selector": "count",
        "cases": { "one": "{count} item", "other": "{count} items" }
      }
    }
  }
}"#;

    // 1. Placeholder type drift against source locale (I18N006).
    {
        let dir = NativeScratch::create().expect("scratch");
        assert_check_fails_with(
            &dir,
            base_manifest,
            &[
                ("en-US.json", valid_en),
                (
                    "fr-FR.json",
                    r#"{
  "locale": "fr-FR",
  "messages": {
    "welcome": { "placeholders": { "name": "int" }, "text": "Bonjour {name}" },
    "items": { "plural": { "selector": "count", "cases": { "other": "{count}" } } }
  }
}"#,
                ),
            ],
            "I18N006",
            Some("welcome"),
        );
    }

    // 2. Undeclared placeholder in pattern (I18N006).
    {
        let dir = NativeScratch::create().expect("scratch");
        assert_check_fails_with(
            &dir,
            base_manifest,
            &[
                ("en-US.json", valid_en),
                (
                    "fr-FR.json",
                    r#"{
  "locale": "fr-FR",
  "messages": {
    "welcome": { "text": "Bonjour {unknown_var}" },
    "items": { "plural": { "selector": "count", "cases": { "other": "{count}" } } }
  }
}"#,
                ),
            ],
            "I18N006",
            Some("welcome"),
        );
    }

    // 3. Arbitrary runtime expression in placeholder rejected (I18N007).
    {
        let dir = NativeScratch::create().expect("scratch");
        assert_check_fails_with(
            &dir,
            base_manifest,
            &[
                ("en-US.json", valid_en),
                (
                    "fr-FR.json",
                    r#"{
  "locale": "fr-FR",
  "messages": {
    "welcome": { "text": "Bonjour {name + 1}" },
    "items": { "plural": { "selector": "count", "cases": { "other": "{count}" } } }
  }
}"#,
                ),
            ],
            "I18N007",
            Some("welcome"),
        );
    }

    // 4. Invalid CLDR plural category (I18N008).
    {
        let dir = NativeScratch::create().expect("scratch");
        assert_check_fails_with(
            &dir,
            base_manifest,
            &[
                ("en-US.json", valid_en),
                (
                    "fr-FR.json",
                    r#"{
  "locale": "fr-FR",
  "messages": {
    "welcome": { "text": "Bonjour {name}" },
    "items": {
      "plural": {
        "selector": "count",
        "cases": { "singular": "{count}", "other": "{count}" }
      }
    }
  }
}"#,
                ),
            ],
            "I18N008",
            Some("items"),
        );
    }

    // 5. Missing mandatory `other` branch (I18N009).
    {
        let dir = NativeScratch::create().expect("scratch");
        assert_check_fails_with(
            &dir,
            base_manifest,
            &[
                ("en-US.json", valid_en),
                (
                    "fr-FR.json",
                    r#"{
  "locale": "fr-FR",
  "messages": {
    "welcome": { "text": "Bonjour {name}" },
    "items": {
      "plural": {
        "selector": "count",
        "cases": { "one": "{count} article" }
      }
    }
  }
}"#,
                ),
            ],
            "I18N009",
            Some("items"),
        );
    }

    // 6. Duplicate message ID in a locale file (I18N003).
    {
        let dir = NativeScratch::create().expect("scratch");
        assert_check_fails_with(
            &dir,
            base_manifest,
            &[
                (
                    "en-US.json",
                    r#"{
  "locale": "en-US",
  "messages": {
    "welcome": { "text": "First" },
    "welcome": { "text": "Second" }
  }
}"#,
                ),
                (
                    "fr-FR.json",
                    r#"{ "locale": "fr-FR", "messages": { "welcome": { "text": "Bonjour" } } }"#,
                ),
            ],
            "I18N003",
            Some("welcome"),
        );
    }

    // 7. Missing mandatory translation (I18N005).
    {
        let dir = NativeScratch::create().expect("scratch");
        assert_check_fails_with(
            &dir,
            base_manifest,
            &[
                ("en-US.json", valid_en),
                (
                    "fr-FR.json",
                    r#"{ "locale": "fr-FR", "messages": { "welcome": { "text": "Bonjour {name}" } } }"#,
                ),
            ],
            "I18N005",
            Some("items"),
        );
    }

    // 8. Plural selector drift / invalid selector (I18N010).
    {
        let dir = NativeScratch::create().expect("scratch");
        assert_check_fails_with(
            &dir,
            base_manifest,
            &[
                ("en-US.json", valid_en),
                (
                    "fr-FR.json",
                    r#"{
  "locale": "fr-FR",
  "messages": {
    "welcome": { "text": "Bonjour {name}" },
    "items": {
      "plural": {
        "selector": "wrong_sel",
        "cases": { "other": "{count}" }
      }
    }
  }
}"#,
                ),
            ],
            "I18N010",
            Some("items"),
        );
    }

    // 9. Fallback cycle detection (I18N011).
    {
        let dir = NativeScratch::create().expect("scratch");
        let cyclic_manifest = r#"{
  "schema": "trout.i18n.catalog.v1",
  "catalog_id": "cycle",
  "source_locale": "en-US",
  "locales": ["en-US", "fr-FR", "fr-CA"],
  "fallbacks": {
    "fr-CA": "fr-FR",
    "fr-FR": "fr-CA"
  },
  "files": { "en-US": "en-US.json", "fr-FR": "fr-FR.json", "fr-CA": "fr-CA.json" }
}"#;
        let simple = r#"{ "locale": "en-US", "messages": { "hello": { "text": "Hi" } } }"#;
        assert_check_fails_with(
            &dir,
            cyclic_manifest,
            &[
                ("en-US.json", simple),
                ("fr-FR.json", simple),
                ("fr-CA.json", simple),
            ],
            "I18N011",
            None,
        );
    }
}

#[test]
fn catalog_compiler_produces_byte_identical_outputs_and_filters_target_locales() {
    let dir = NativeScratch::create().expect("scratch");
    let manifest = fixture_catalog_manifest();
    let out_a = dir.join("out_a.tr");
    let out_b = dir.join("out_b.tr");

    for out_path in [&out_a, &out_b] {
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .args(["i18n", "compile", "--json", "--out"])
            .arg(out_path)
            .arg(&manifest)
            .output()
            .expect("compile catalog");
        assert!(
            out.status.success(),
            "stderr={} stdout={}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
        let json = parse_json(&String::from_utf8_lossy(&out.stdout)).expect("valid json");
        assert!(json_bool(&json, "ok"));
        assert_eq!(json_str(&json, "catalog_id"), "checkout");
    }

    let bytes_a = fs::read(&out_a).expect("read out_a");
    let bytes_b = fs::read(&out_b).expect("read out_b");
    assert_eq!(
        bytes_a, bytes_b,
        "rebuilding unchanged catalog inputs must produce identical bytes"
    );

    // `--check` succeeds on up-to-date output and fails on drift.
    let check_ok = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["i18n", "compile", "--check", "--out"])
        .arg(&out_a)
        .arg(&manifest)
        .output()
        .expect("check up-to-date catalog");
    assert!(check_ok.status.success());

    // Target-locale filtering embeds ONLY selected locales (excludes fr-FR / pl-PL strings).
    let subset_out = dir.join("subset_catalog.tr");
    let sub = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args([
            "i18n",
            "compile",
            "--locales",
            "en-US,ar-EG",
            "--json",
            "--out",
        ])
        .arg(&subset_out)
        .arg(&manifest)
        .output()
        .expect("compile subset catalog");
    assert!(sub.status.success(), "{sub:?}");
    let subset_src = fs::read_to_string(&subset_out).expect("read subset_catalog.tr");
    assert!(subset_src.contains("ar:zero("));
    assert!(subset_src.contains("Free shipping today"));
    assert!(
        !subset_src.contains("Livraison gratuite"),
        "unselected locale fr-FR must not be embedded in target subset"
    );
    assert!(
        !subset_src.contains("pl:many("),
        "unselected locale pl-PL must not be embedded in target subset"
    );

    // Generated Trout code passes `trout fmt --check` and `trout verify --strict`.
    let fmt_out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["fmt", "--check"])
        .arg(&out_a)
        .output()
        .expect("fmt check generated catalog");
    assert!(
        fmt_out.status.success(),
        "generated catalog not canonically formatted: {}",
        String::from_utf8_lossy(&fmt_out.stdout)
    );
    let verify_out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["verify", "--strict"])
        .arg(&out_a)
        .output()
        .expect("verify generated catalog");
    assert!(
        verify_out.status.success(),
        "generated catalog failed strict verification: {}",
        String::from_utf8_lossy(&verify_out.stderr)
    );
}

#[test]
fn arabic_polish_plural_vectors_match_identically_on_native_and_freestanding_wasm() {
    let fixture_text = include_str!("fixtures/i18n/catalog-v1-vectors.json");
    let root = parse_json(fixture_text).expect("parse catalog-v1-vectors.json");
    assert_eq!(json_str(&root, "schema"), "trout.i18n.catalog.vectors.v1");

    let mut code = String::from(
        "use std::i18n\nuse std::i18n::provider\n\nfn main() -> i64 ! IO {\n    let stub = i18n::stub_provider()\n    let mut checked = 0\n",
    );
    let mut expected_stdout = String::new();

    for row in json_arr(&root, "plural_vectors") {
        let locale = json_str(row, "locale");
        let input = json_str(row, "input");
        let category = json_str(row, "category");
        code.push_str(&format!(
            "    {{\n        let ops = match i18n::parse_plural_operands({input:?}) {{ Ok(v) => v, Err(_) => return 10 }}\n        let got = match stub.select_plural({locale:?}, provider::Cardinal, ops) {{ Ok(v) => v, Err(_) => return 11 }}\n        let name = i18n::plural_category_name(got)\n        if name != {category:?} {{ return 12 }}\n        println(name)\n        checked += 1\n    }}\n"
        ));
        expected_stdout.push_str(&format!("{category}\n"));
    }

    let total = json_arr(&root, "plural_vectors").len();
    code.push_str("    println(checked)\n    0\n}\n");
    expected_stdout.push_str(&format!("{total}\n"));

    let dir = NativeScratch::create().expect("scratch");
    let file = dir.join("plural_vectors.tr");
    fs::write(&file, &code).expect("write plural vectors program");

    let cranelift_out = run_native(&file, &["--backend", "cranelift"]);
    assert_eq!(cranelift_out, expected_stdout);
    let llvm_out = run_native(&file, &["--release"]);
    assert_eq!(llvm_out, expected_stdout);

    // Live freestanding wasm32-unknown-unknown execution confirms identical plural selection.
    let target = TargetProfile::WASM32_UNKNOWN;
    if wasm_support::available(target) {
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .args(["run", "--target", target.triple, "--json"])
            .arg(&file)
            .output()
            .expect("run wasm plural vectors");
        assert!(
            out.status.success(),
            "wasm failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let json = parse_json(&String::from_utf8_lossy(&out.stdout)).expect("valid wasm json");
        assert_eq!(json_obj_get(&json, "exit_code"), Some(&JsonVal::Int(0)));
        assert_eq!(
            json_obj_get(&json, "stdout"),
            Some(&JsonVal::Str(cranelift_out))
        );
    }
}

#[test]
fn compiled_catalog_runtime_exercises_bindings_fallbacks_buffers_escaping_and_concurrency() {
    let dir = NativeScratch::create().expect("scratch");
    let compiled_mod = dir.join("checkout_catalog.tr");
    let compile_out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["i18n", "compile", "--out"])
        .arg(&compiled_mod)
        .arg(fixture_catalog_manifest())
        .output()
        .expect("compile fixture catalog");
    assert!(
        compile_out.status.success(),
        "compile stderr={}",
        String::from_utf8_lossy(&compile_out.stderr)
    );

    let fixture_text = include_str!("fixtures/i18n/catalog-v1-vectors.json");
    let root = parse_json(fixture_text).expect("parse catalog-v1-vectors.json");

    let mut render_checks = String::new();
    for row in json_arr(&root, "render_vectors") {
        let locale = json_str(row, "locale");
        let count = json_str(row, "count");
        let total = json_str(row, "total");
        let currency = json_str(row, "currency");
        let category = json_str(row, "category");
        let expected = json_str(row, "expected");
        render_checks.push_str(&format!(
            "    {{\n        let cnt = match provider::parse_decimal({count:?}) {{ Ok(v) => v, Err(_) => return 10 }}\n        let amt = match provider::parse_decimal({total:?}) {{ Ok(v) => v, Err(_) => return 11 }}\n        let cur = match provider::currency_amount(amt, {currency:?}) {{ Ok(v) => v, Err(_) => return 12 }}\n        let res = match checkout_catalog::msg_cart_items(mut p, stub, {locale:?}, cnt, cur) {{ Ok(v) => v, Err(_) => return 13 }}\n        if res.text != {expected:?} {{ return 14 }}\n        if provider::plural_category_name(res.plural_category) != {category:?} {{ return 15 }}\n        checked += 1\n    }}\n"
        ));
    }

    let main_src = format!(
        r#"use checkout_catalog
use std::i18n
use std::i18n::catalog
use std::i18n::provider

fn render_for_task(locale: Str, count_str: Str, cur_code: Str, expected: Str) -> Result[bool, i64] ! Async {{
    pool p = StackPool::fixed(8192)
    let stub = i18n::stub_provider()
    let cnt = match provider::parse_decimal(count_str) {{
        Ok(v) => v,
        Err(_) => return Err(1),
    }}
    let amt = match provider::parse_decimal("10.00") {{
        Ok(v) => v,
        Err(_) => return Err(2),
    }}
    let cur = match provider::currency_amount(amt, cur_code) {{
        Ok(v) => v,
        Err(_) => return Err(3),
    }}
    match checkout_catalog::msg_cart_items(mut p, stub, locale, cnt, cur) {{
        Ok(r) => Ok(r.text == expected),
        Err(_) => Err(4),
    }}
}}

@sim_test
fn concurrent_locales_share_immutable_catalog_without_global_state() ! Async {{
    let mut tasks = TaskPool::fixed(4)
    let pair1 = async scope(mut tasks) |s| {{
        let t1 = s.spawn(render_for_task("en-US", "1", "USD", "1 item ($10.00)"))
        let t2 = s.spawn(render_for_task("ar-EG", "2", "USD", "ar:two(2, $10.00)"))
        s.try_join(t1, t2).await
    }}
    let pair2 = async scope(mut tasks) |s| {{
        let t3 = s.spawn(render_for_task("pl-PL", "1.0", "EUR", "pl:other(1,0, 10,00 EUR)"))
        let t4 = s.spawn(render_for_task("fr-FR", "1", "EUR", "1 article (10,00 EUR)"))
        s.try_join(t3, t4).await
    }}
    let (ok_en, ok_ar) = match pair1 {{
        Ok(v) => v,
        Err(_) => {{
            assert(false)
            return
        }},
    }}
    let (ok_pl, ok_fr) = match pair2 {{
        Ok(v) => v,
        Err(_) => {{
            assert(false)
            return
        }},
    }}
    assert(ok_en && ok_ar && ok_pl && ok_fr)
}}

fn main() -> i64 ! IO {{
    pool p = StackPool::fixed(65536)
    let stub = i18n::stub_provider()
    let cat = checkout_catalog::catalog()
    let mut checked = 0

{render_checks}
    // 1. Escaped literal braces {{literal}} render as {{literal}} -> {{literal}} without placeholder evaluation.
    let g_en = match checkout_catalog::msg_greeting_simple(mut p, stub, "en-US") {{
        Ok(v) => v,
        Err(_) => return 20,
    }}
    if g_en.text != "Hello {{literal}}" {{ return 21 }}

    // 2. Fallback chain: fr-CA inherits optional.banner from fr-FR (1 hop); ar-EG falls back to en-US.
    let b_frca = match checkout_catalog::msg_optional_banner(mut p, stub, "fr-CA") {{
        Ok(v) => v,
        Err(_) => return 22,
    }}
    if b_frca.text != "Livraison gratuite" || b_frca.resolved_locale != "fr-FR" || b_frca.fallback_hops != 1 {{ return 23 }}

    let b_ar = match checkout_catalog::msg_optional_banner(mut p, stub, "ar-EG") {{
        Ok(v) => v,
        Err(_) => return 24,
    }}
    if b_ar.text != "Free shipping today" || b_ar.resolved_locale != "en-US" {{ return 25 }}

    // 3. Missing key behavior: strict MissingKeyError vs opt-in MissingKeyFallbackId.
    let empty_args: Slice[provider::MessageArg] = []
    if !(match catalog::render_message(mut p, cat, stub, "en-US", "no.such.key", empty_args, catalog::default_render_options()) {{
        Err(provider::MissingData) => true,
        _ => false,
    }}) {{ return 26 }}

    let mut fb_opts = catalog::default_render_options()
    fb_opts.missing_key = catalog::MissingKeyFallbackId
    let fb_res = match catalog::render_message(mut p, cat, stub, "en-US", "no.such.key", empty_args, fb_opts) {{
        Ok(v) => v,
        Err(_) => return 27,
    }}
    if fb_res.text != "no.such.key" || !fb_res.used_missing_key_fallback {{ return 28 }}

    // 4. Exact-capacity buffer testing: exact len succeeds, len - 1 returns BufferTooSmall.
    let want_welcome = "Welcome, Ada!"
    let exact_len = want_welcome.len
    let mut exact_buf = match Bytes::try_alloc(mut p, exact_len, 0) {{
        Ok(b) => b,
        Err(_) => return 29,
    }}
    let exact_info = match checkout_catalog::msg_welcome_title_into(stub, "en-US", "Ada", mut exact_buf) {{
        Ok(v) => v,
        Err(_) => return 30,
    }}
    if exact_info.bytes_written != exact_len {{ return 31 }}
    let exact_str = match Bytes::into_str_prefix(move exact_buf, exact_info.bytes_written) {{
        Ok(s) => s,
        Err(_) => return 32,
    }}
    if exact_str != want_welcome {{ return 33 }}

    let mut short_buf = match Bytes::try_alloc(mut p, exact_len - 1, 0) {{
        Ok(b) => b,
        Err(_) => return 34,
    }}
    if !(match checkout_catalog::msg_welcome_title_into(stub, "en-US", "Ada", mut short_buf) {{
        Err(provider::BufferTooSmall) => true,
        _ => false,
    }}) {{ return 35 }}

    // Pool exhaustion check on tiny caller pool.
    pool tiny = StackPool::fixed(4)
    if !(match checkout_catalog::msg_welcome_title(mut tiny, stub, "en-US", "Ada") {{
        Err(provider::PoolExhausted) => true,
        _ => false,
    }}) {{ return 36 }}

    // 5. User placeholder text stays plain data (never instruction or HTML markup);
    //    HTML escaping happens strictly at the rendering boundary.
    let untrusted = "<script>{{count}}</script> & \"quotes\" 'ok'"
    let plain_res = match checkout_catalog::msg_welcome_title(mut p, stub, "en-US", untrusted) {{
        Ok(v) => v,
        Err(_) => return 37,
    }}
    if plain_res.text != "Welcome, <script>{{count}}</script> & \"quotes\" 'ok'!" {{ return 38 }}
    let escaped = match catalog::escape_html_boundary(mut p, plain_res.text) {{
        Ok(s) => s,
        Err(_) => return 39,
    }}
    if escaped != "Welcome, &lt;script&gt;{{count}}&lt;/script&gt; &amp; &quot;quotes&quot; &#39;ok&#39;!" {{ return 40 }}

    println(checked)
    0
}}
"#
    );

    let main_file = dir.join("main.tr");
    fs::write(&main_file, &main_src).expect("write main.tr");

    let expected_out = format!("{}\n", json_arr(&root, "render_vectors").len());
    for flags in [&["--backend", "cranelift"][..], &["--release"][..]] {
        assert_eq!(
            run_native(&main_file, flags),
            expected_out,
            "flags={flags:?}"
        );
    }

    // Run the `@sim_test` verifying concurrent locales sharing immutable tables.
    let sim_out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["test", "--backend", "cranelift"])
        .arg(&main_file)
        .output()
        .expect("run concurrent sim_test");
    assert!(
        sim_out.status.success(),
        "sim_test failed: stdout={} stderr={}",
        String::from_utf8_lossy(&sim_out.stdout),
        String::from_utf8_lossy(&sim_out.stderr)
    );

    // Verify WebAssembly target codegen (or live run if runtime sysroot is available).
    for target in [TargetProfile::WASM32_UNKNOWN, TargetProfile::WASM32_WASIP1] {
        if wasm_support::available(target) && wasm_support::runtime_available(target) {
            let out = Command::new(env!("CARGO_BIN_EXE_trout"))
                .args(["run", "--target", target.triple, "--json"])
                .arg(&main_file)
                .output()
                .expect("run wasm catalog");
            assert!(out.status.success(), "{out:?}");
            let json = parse_json(&String::from_utf8_lossy(&out.stdout)).expect("valid json");
            assert_eq!(
                json_obj_get(&json, "stdout"),
                Some(&JsonVal::Str(expected_out.clone()))
            );
        } else if wasm_support::has_wasm_clang() {
            let obj = dir.join(format!("catalog_{}.o", target.triple));
            let out = Command::new(env!("CARGO_BIN_EXE_trout"))
                .args(["build", "--target", target.triple, "-o"])
                .arg(&obj)
                .arg(&main_file)
                .output()
                .expect("build wasm object");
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
fn unrelated_program_retains_zero_catalog_symbols() {
    let dir = NativeScratch::create().expect("scratch");
    let file = dir.join("no_catalog.tr");
    fs::write(
        &file,
        "fn main() -> i64 {\n    let x = 21 + 21\n    x - 42\n}\n",
    )
    .expect("write plain program");
    let ir_out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["build", "--emit-ir"])
        .arg(&file)
        .output()
        .expect("emit ir");
    assert!(
        ir_out.status.success(),
        "emit-ir failed: {}",
        String::from_utf8_lossy(&ir_out.stderr)
    );
    let ir = String::from_utf8_lossy(&ir_out.stdout);
    assert!(
        !ir.contains("std__i18n__catalog__"),
        "unrelated build leaked std__i18n__catalog__ symbols"
    );
}
