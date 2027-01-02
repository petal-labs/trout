//! End-to-end integration tests for `std::i18n` (#295):
//! - BCP 47 tag parsing, canonicalization, pinned IANA aliases, duplicate rejection, and capacity bounds
//! - RFC 4647 lookup, truncation without dangling singletons, catalog inheritance separation, and explicit policies
//! - Shared versioned `LocaleProvider` contract, `StubProvider`, `DisabledProvider`, and custom provider swap
//! - Shared machine-readable fixtures (`fixtures/i18n/contract-v1-vectors.json`) for #292 and #294
//! - Offline execution across Cranelift, LLVM release, and WebAssembly (`wasm32-unknown-unknown`, `wasm32-wasip1`)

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

const EXPECTED_EXAMPLE_STDOUT: &str = "\
zh-Hant
ltr
Asia/Taipei
0
rtl
Africa/Cairo
ltr
Europe/Paris
checkout:summary[other](price=1 234,50 EUR,when=2027-01-02 09:30 Europe/Paris[u-ca=gregory])
9,007,199,254,740,993
1
1
";

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root")
}

fn run_native_example(example: &Path, flags: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .arg("run")
        .args(flags)
        .arg(example)
        .output()
        .expect("run trout example");
    assert!(
        out.status.success(),
        "flags={flags:?} status={} stdout={} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn i18n_example_runs_identically_on_native_and_wasm() {
    let example = repo_root().join("examples/runnable/i18n_contract.tr");
    for flags in [&["--backend", "cranelift"][..], &["--release"][..]] {
        let stdout = run_native_example(&example, flags);
        assert_eq!(stdout, EXPECTED_EXAMPLE_STDOUT, "flags={flags:?}");
    }
    for target in [TargetProfile::WASM32_UNKNOWN, TargetProfile::WASM32_WASIP1] {
        if wasm_support::available(target) && wasm_support::runtime_available(target) {
            let out = Command::new(env!("CARGO_BIN_EXE_trout"))
                .args(["run", "--target", target.triple, "--json"])
                .arg(&example)
                .output()
                .expect("run wasm i18n example");
            assert!(
                out.status.success(),
                "target={} stdout={} stderr={}",
                target.triple,
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let json = parse_json(&String::from_utf8_lossy(&out.stdout)).expect("valid json");
            assert_eq!(
                json_obj_get(&json, "stdout"),
                Some(&JsonVal::Str(EXPECTED_EXAMPLE_STDOUT.to_string())),
                "target={}",
                target.triple
            );
            assert_eq!(
                json_obj_get(&json, "exit_code"),
                Some(&JsonVal::Int(0)),
                "target={}",
                target.triple
            );
        } else if wasm_support::has_wasm_clang() {
            let dir = NativeScratch::create().expect("scratch dir");
            let obj = dir.join("i18n_contract.o");
            let out = Command::new(env!("CARGO_BIN_EXE_trout"))
                .args(["build", "--target", target.triple, "-o"])
                .arg(&obj)
                .arg(&example)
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

fn json_str<'a>(obj: &'a JsonVal, key: &str) -> &'a str {
    match json_obj_get(obj, key) {
        Some(JsonVal::Str(s)) => s.as_str(),
        other => panic!("expected string for key {key:?}, got {other:?}"),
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

#[test]
fn shared_contract_v1_fixture_vectors_pass_offline_on_native_and_wasm() {
    let fixture_text = include_str!("fixtures/i18n/contract-v1-vectors.json");
    let root = parse_json(fixture_text).expect("parse contract-v1-vectors.json");
    assert_eq!(json_str(&root, "schema"), "trout.i18n.contract.v1");
    assert_eq!(json_str(&root, "iana_registry_date"), "2025-08-25");

    let mut code = String::from(
        "use std::i18n\nuse std::i18n::tag\nuse std::i18n::lookup\nuse std::i18n::provider\n\nfn main() -> i64 ! IO {\n    pool p = StackPool::fixed(32768)\n    let stub = i18n::stub_provider()\n    let mut checked = 0\n",
    );

    // 1. Tag cases
    for row in json_arr(&root, "tag_cases") {
        let input = json_str(row, "input");
        let syntactic = json_str(row, "syntactic");
        let canonical = json_str(row, "canonical");
        let status = json_str(row, "alias_status");
        let dir = json_str(row, "direction");
        let dir_variant = if dir == "Rtl" {
            "lookup::DirRtl"
        } else {
            "lookup::DirLtr"
        };
        code.push_str(&format!(
            "    {{\n        let c = match i18n::canonicalize(mut p, {input:?}) {{ Ok(v) => v, Err(_) => return 10 }}\n        if c.syntactic != {syntactic:?} || c.canonical != {canonical:?} {{ return 11 }}\n        if !(match c.alias_status {{ tag::{status} => true, _ => false }}) {{ return 12 }}\n        if !(match i18n::infer_direction(c.tag) {{ {dir_variant} => true, _ => false }}) {{ return 13 }}\n        checked += 1\n    }}\n"
        ));
    }

    // 2. Invalid tag cases
    for row in json_arr(&root, "invalid_tag_cases") {
        let input = json_str(row, "input");
        let err = json_str(row, "error");
        code.push_str(&format!(
            "    if !(match i18n::parse_tag({input:?}) {{ Err(tag::{err}) => true, _ => false }}) {{ return 20 }}\n    checked += 1\n"
        ));
    }

    // 3. Lookup cases
    for row in json_arr(&root, "lookup_cases") {
        let requested = json_str(row, "requested");
        let default_locale = json_str(row, "default_locale");
        let resolved = json_str(row, "resolved");
        let reason = json_str(row, "fallback_reason");
        let steps = json_int(row, "truncation_steps");
        let supported: Vec<String> = json_arr(row, "supported")
            .iter()
            .map(|v| match v {
                JsonVal::Str(s) => format!("{s:?}"),
                _ => panic!("expected string in supported"),
            })
            .collect();
        code.push_str(&format!(
            "    {{\n        let sup: Slice[Str] = [{}]\n        let cfg = i18n::default_lookup_config({default_locale:?})\n        let ctx = match i18n::lookup_locale(mut p, {requested:?}, sup, cfg) {{ Ok(v) => v, Err(_) => return 30 }}\n        if ctx.resolved != {resolved:?} || ctx.truncation_steps != {steps} {{ return 31 }}\n        if !(match ctx.fallback_reason {{ lookup::{reason} => true, _ => false }}) {{ return 32 }}\n        checked += 1\n    }}\n",
            supported.join(", ")
        ));
    }

    // 4. Catalog inheritance cases
    for row in json_arr(&root, "catalog_inheritance_cases") {
        let t = json_str(row, "tag");
        let parent = json_str(row, "parent");
        let reason = json_str(row, "reason");
        code.push_str(&format!(
            "    {{\n        let cp = i18n::catalog_parent({t:?})\n        if cp.parent != {parent:?} {{ return 40 }}\n        if !(match cp.reason {{ lookup::{reason} => true, _ => false }}) {{ return 41 }}\n        checked += 1\n    }}\n"
        ));
    }

    // 5. Plural cases
    for row in json_arr(&root, "plural_cases") {
        let locale = json_str(row, "locale");
        let input = json_str(row, "input");
        let cat = json_str(row, "category");
        code.push_str(&format!(
            "    {{\n        let ops = match i18n::parse_plural_operands({input:?}) {{ Ok(v) => v, Err(_) => return 50 }}\n        let got = match stub.select_plural({locale:?}, provider::Cardinal, ops) {{ Ok(v) => v, Err(_) => return 51 }}\n        if i18n::plural_category_name(got) != {cat:?} {{ return 52 }}\n        checked += 1\n    }}\n"
        ));
    }

    // 6. Decimal & currency cases
    for row in json_arr(&root, "decimal_and_currency_cases") {
        let locale = json_str(row, "locale");
        let val = json_str(row, "value");
        let expected = json_str(row, "stub_formatted");
        if let Some(JsonVal::Str(currency)) = json_obj_get(row, "currency") {
            code.push_str(&format!(
                "    {{\n        let d = match i18n::parse_decimal({val:?}) {{ Ok(v) => v, Err(_) => return 60 }}\n        let cur = match i18n::currency_amount(d, {currency:?}) {{ Ok(v) => v, Err(_) => return 61 }}\n        let got = match stub.format_currency(mut p, {locale:?}, cur, i18n::default_currency_options()) {{ Ok(v) => v, Err(_) => return 62 }}\n        if got != {expected:?} {{ return 63 }}\n        checked += 1\n    }}\n"
            ));
        } else {
            code.push_str(&format!(
                "    {{\n        let d = match i18n::parse_decimal({val:?}) {{ Ok(v) => v, Err(_) => return 64 }}\n        let got = match stub.format_decimal(mut p, {locale:?}, d, i18n::default_decimal_options()) {{ Ok(v) => v, Err(_) => return 65 }}\n        if got != {expected:?} {{ return 66 }}\n        checked += 1\n    }}\n"
            ));
        }
    }

    let expected_total = json_arr(&root, "tag_cases").len()
        + json_arr(&root, "invalid_tag_cases").len()
        + json_arr(&root, "lookup_cases").len()
        + json_arr(&root, "catalog_inheritance_cases").len()
        + json_arr(&root, "plural_cases").len()
        + json_arr(&root, "decimal_and_currency_cases").len();

    code.push_str("    println(checked)\n    0\n}\n");

    let dir = NativeScratch::create().expect("scratch dir");
    let file = dir.join("vectors.tr");
    fs::write(&file, &code).expect("write generated fixture runner");

    let expected_out = format!("{expected_total}\n");
    for flags in [&["--backend", "cranelift"][..], &["--release"][..]] {
        assert_eq!(run_native_example(&file, flags), expected_out);
    }
    if wasm_support::available(TargetProfile::WASM32_UNKNOWN)
        && wasm_support::runtime_available(TargetProfile::WASM32_UNKNOWN)
    {
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .args([
                "run",
                "--target",
                TargetProfile::WASM32_UNKNOWN.triple,
                "--json",
            ])
            .arg(&file)
            .output()
            .expect("run wasm fixture vectors");
        assert!(out.status.success(), "{out:?}");
        let json = parse_json(&String::from_utf8_lossy(&out.stdout)).expect("valid json");
        assert_eq!(
            json_obj_get(&json, "stdout"),
            Some(&JsonVal::Str(expected_out))
        );
    }
}

#[test]
fn freestanding_wasm_runs_pure_parser_truncation_plurals_and_collation_without_runtime() {
    let target = TargetProfile::WASM32_UNKNOWN;
    if !wasm_support::available(target) {
        return;
    }
    let dir = NativeScratch::create().expect("scratch dir");
    let file = dir.join("wasm_pure_i18n.tr");
    fs::write(
        &file,
        r#"use std::i18n
use std::i18n::lookup
use std::i18n::provider
use std::slice

fn main() -> i64 ! IO {
    let t = match i18n::parse_tag("en-US-u-nu-latn") {
        Ok(v) => v,
        Err(_) => return 1,
    }
    println(t.language)
    println(t.region)
    let step1 = match i18n::truncate_tag_once("en-US-u-nu-latn") {
        Some(v) => v,
        None => return 2,
    }
    let step2 = match i18n::truncate_tag_once(step1) {
        Some(v) => v,
        None => return 3,
    }
    println(step2)
    let p_zh = i18n::catalog_parent("zh-Hant")
    println(match p_zh.reason {
        lookup::InheritanceScriptBoundary => "boundary",
        _ => "other",
    })
    let stub = i18n::stub_provider()
    let ops = match i18n::parse_plural_operands("1.0") {
        Ok(v) => v,
        Err(_) => return 4,
    }
    let cat_en = match stub.select_plural("en-US", provider::Cardinal, ops) {
        Ok(c) => i18n::plural_category_name(c),
        Err(_) => return 5,
    }
    let cat_ar = match stub.select_plural("ar-EG", provider::Cardinal, i18n::plural_operands_from_i64(2)) {
        Ok(c) => i18n::plural_category_name(c),
        Err(_) => return 6,
    }
    let cat_pl = match stub.select_plural("pl-PL", provider::Cardinal, i18n::plural_operands_from_i64(3)) {
        Ok(c) => i18n::plural_category_name(c),
        Err(_) => return 7,
    }
    println(cat_en)
    println(cat_ar)
    println(cat_pl)
    let mut col = i18n::default_collation_options()
    col.numeric = true
    println(match stub.compare_strings("en-US", "v2", "v10", col) {
        Ok(slice::Less) => "less",
        _ => "not_less",
    })
    0
}
"#,
    )
    .expect("write freestanding wasm test");
    let out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["run", "--target", target.triple, "--json"])
        .arg(&file)
        .output()
        .expect("run freestanding wasm test");
    assert!(
        out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let json = parse_json(&String::from_utf8_lossy(&out.stdout)).expect("valid json");
    assert_eq!(
        json_obj_get(&json, "stdout"),
        Some(&JsonVal::Str(
            "en\nUS\nen-US\nboundary\nother\ntwo\nfew\nless\n".to_string()
        ))
    );
    assert_eq!(json_obj_get(&json, "exit_code"), Some(&JsonVal::Int(0)));
}

#[test]
fn custom_provider_swap_and_no_use_dead_strip() {
    let dir = NativeScratch::create().expect("scratch dir");
    let swap = dir.join("provider_swap.tr");
    fs::write(
        &swap,
        r#"use std::i18n
use std::i18n::provider
use std::slice

struct CustomMockProvider {
    tag: Str,
}

fn copy_label(mut p: @stack, s: Str) -> Result[Str, i18n::I18nError] @p ! Alloc(p) {
    let b = match Bytes::from_str(mut p, s) {
        Ok(v) => v,
        Err(_) => return Err(provider::PoolExhausted),
    }
    match Bytes::into_str(move b) {
        Ok(res) => Ok(res),
        Err(_) => Err(provider::PoolExhausted),
    }
}

impl i18n::LocaleProvider for CustomMockProvider {
    pub fn contract_version(self) -> i18n::ContractVersion {
        i18n::current_contract_version()
    }

    pub fn capabilities(self) -> i18n::ProviderCapabilities {
        i18n::ProviderCapabilities {
            contract: i18n::current_contract_version(),
            kind: provider::NativeProvider,
            flags: i18n::CAP_PLURALS | i18n::CAP_MESSAGES,
            data_version: self.tag,
        }
    }

    pub fn select_plural(self, locale: Str, rule: i18n::PluralRuleType, operands: i18n::PluralOperands) -> Result[i18n::PluralCategory, i18n::I18nError] {
        Ok(provider::PluralFew)
    }

    pub fn format_decimal(self, mut p: @stack, locale: Str, amount: i18n::DecimalAmount, options: i18n::DecimalFormatOptions) -> Result[Str, i18n::I18nError] @p ! Alloc(p) {
        Err(provider::UnsupportedFeature)
    }

    pub fn format_currency(self, mut p: @stack, locale: Str, amount: i18n::CurrencyAmount, options: i18n::CurrencyFormatOptions) -> Result[Str, i18n::I18nError] @p ! Alloc(p) {
        Err(provider::UnsupportedFeature)
    }

    pub fn format_date(self, mut p: @stack, locale: Str, input: i18n::ZonedDateInput, options: i18n::DateFormatOptions) -> Result[Str, i18n::I18nError] @p ! Alloc(p) {
        Err(provider::UnsupportedFeature)
    }

    pub fn compare_strings(self, locale: Str, left: Str, right: Str, options: i18n::CollationOptions) -> Result[slice::Ordering, i18n::I18nError] {
        Err(provider::UnsupportedFeature)
    }

    pub fn select_message(self, mut p: @stack, request: i18n::MessageRequest, args: Slice[i18n::MessageArg]) -> Result[Str, i18n::I18nError] @p ! Alloc(p) {
        copy_label(mut p, self.tag)
    }
}

fn call_consumer[P: i18n::LocaleProvider](prov: P, mut p: @stack, locale: Str) -> Result[Str, i18n::I18nError] @p ! Alloc(p) {
    let cat = prov.select_plural(locale, provider::Cardinal, i18n::plural_operands_from_i64(3))?
    let msg_req = i18n::message_request_plural("app", "greet", locale, cat)
    let empty: Slice[i18n::MessageArg] = []
    prov.select_message(mut p, msg_req, empty)
}

fn main() -> i64 ! IO {
    pool p = StackPool::fixed(4096)
    let stub = i18n::stub_provider()
    let custom = CustomMockProvider { tag: "native-mock-v1" }
    let a = match call_consumer[i18n::StubProvider](stub, mut p, "ar-EG") {
        Ok(s) => s,
        Err(_) => return 1,
    }
    let b = match call_consumer[CustomMockProvider](custom, mut p, "ar-EG") {
        Ok(s) => s,
        Err(_) => return 2,
    }
    println(a)
    println(b)
    0
}
"#,
    )
    .expect("write swap test");

    assert_eq!(
        run_native_example(&swap, &["--backend", "cranelift"]),
        "app:greet[few]\nnative-mock-v1\n"
    );

    // No-use control: a program that does not import std::i18n compiles cleanly with no i18n symbols.
    let noop = dir.join("noop.tr");
    fs::write(&noop, "fn main() -> i64 { 0 }\n").expect("write noop");
    let ir_out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["build", "--release", "--emit-ir"])
        .arg(&noop)
        .output()
        .expect("emit llvm ir");
    assert!(ir_out.status.success(), "{ir_out:?}");
    let ir = String::from_utf8_lossy(&ir_out.stdout);
    assert!(
        !ir.contains("std__i18n__"),
        "no-use program must not retain any std::i18n symbols"
    );
}
