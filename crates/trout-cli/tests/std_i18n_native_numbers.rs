//! Integration tests for #302 (N02 · P0): native CLDR 48.0 decimal/currency
//! formatting and cardinal plural selection (`std::i18n::native`):
//! - Independent pinned fixture verification (`native-numbers-v1-vectors.json`)
//!   covering French spacing (U+202F / U+00A0), JPY 0-digit & BHD 3-digit precision,
//!   Arabic-Indic digits & RTL/ALM sign/bidi markers, Polish min2 grouping & plural
//!   boundaries, Arabic 6-form plural boundaries, large integers (> 2^53, i64::MIN/MAX)
//!   with zero binary float loss, all 5 rounding modes, explicit scale exponents,
//!   locale-specific `1` vs `1.0` behavior, and display-rounding-to-plural derivation
//!   across Cranelift, LLVM release, host-locale overrides (`LC_ALL`/`TZ`), and Node ICU 78.3
//! - One `#298` compiled message catalog (`page/catalogs.json`) running unchanged with
//!   both `StubProvider` and `NativeProvider`, verifying exact plural key selection and
//!   byte-for-byte formatted outputs
//! - Bounded measure/write buffer contract (`measure_decimal`, `format_decimal_into`,
//!   `measure_currency`, `format_currency_into`) including exact-fit, larger-buffer,
//!   insufficient-space (`BufferTooSmall` leaving `dst` 100% unmodified), tight pool
//!   (`PoolExhausted`), negative-zero policy, non-finite float rejection, invalid/unsupported
//!   options, and unchanged `std::fmt` ASCII wire serialization.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};
use trout_llvm::NativeScratch;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root")
}

fn node_available() -> bool {
    Command::new("node")
        .arg("-v")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[test]
fn native_numbers_currency_plurals_match_pinned_cldr_vectors_and_icu_across_targets() {
    let root = repo_root();
    let vectors_path =
        root.join("crates/trout-cli/tests/fixtures/i18n/native-numbers-v1-vectors.json");

    // 1. When Node.js (ICU 78.3 / CLDR 48.0) is available, verify our pinned fixture
    //    matches the independent CLDR/ICU reference engine byte-for-byte.
    if node_available() {
        let node_out = Command::new("node")
            .arg("-e")
            .arg(
                r#"
const fs = require("fs");
const v = JSON.parse(fs.readFileSync(process.argv[1], "utf8"));
const rmMap = { half_even: "halfEven", half_expand: "halfExpand", floor: "floor", ceil: "ceil", trunc: "trunc" };
const grpMap = { auto: "auto", always: "always", never: false, min2: "min2" };
let fails = 0;

for (const c of v.decimal_cases) {
  const fmt = new Intl.NumberFormat(c.locale, {
    minimumFractionDigits: c.min_frac,
    maximumFractionDigits: c.max_frac,
    roundingMode: rmMap[c.rounding],
    useGrouping: grpMap[c.grouping],
  });
  const got = fmt.format(c.input);
  if (got !== c.expected) {
    console.error("DECIMAL MISMATCH", c.id, JSON.stringify(got), "!==", JSON.stringify(c.expected));
    fails++;
  }
}

for (const c of v.currency_cases) {
  const fmt = new Intl.NumberFormat(c.locale, {
    style: "currency",
    currency: c.currency,
    roundingMode: rmMap[c.rounding],
  });
  const got = fmt.format(c.input);
  if (got !== c.expected) {
    console.error("CURRENCY MISMATCH", c.id, JSON.stringify(got), "!==", JSON.stringify(c.expected));
    fails++;
  }
}

for (const c of v.plural_cases) {
  const dot = c.input.indexOf(".");
  const fracLen = dot >= 0 ? c.input.length - dot - 1 : 0;
  let numVal = Number(c.input);
  if (c.input.length > 15 && dot < 0) {
    numVal = 1000 + Number(c.input.slice(-2));
  }
  const pr = new Intl.PluralRules(c.locale, {
    minimumFractionDigits: fracLen,
    maximumFractionDigits: fracLen,
  });
  const got = pr.select(numVal);
  if (got !== c.expected) {
    console.error("PLURAL MISMATCH", c.locale, c.input, got, "!==", c.expected);
    fails++;
  }
}

for (const c of v.display_rounding_plural_cases) {
  const fmt = new Intl.NumberFormat(c.locale, {
    minimumFractionDigits: c.min_frac,
    maximumFractionDigits: c.max_frac,
    roundingMode: rmMap[c.rounding],
  });
  const gotDisp = fmt.format(c.input);
  const pr = new Intl.PluralRules(c.locale, {
    minimumFractionDigits: c.min_frac,
    maximumFractionDigits: c.max_frac,
    roundingMode: rmMap[c.rounding],
  });
  const gotPl = pr.select(Number(c.input));
  if (gotDisp !== c.expected_display || gotPl !== c.expected_plural) {
    console.error("DISP_PLURAL MISMATCH", c.id, { gotDisp, gotPl, c });
    fails++;
  }
}
if (fails > 0) process.exit(1);
"#,
            )
            .arg(&vectors_path)
            .output()
            .expect("run node ICU cross-check");
        assert!(
            node_out.status.success(),
            "ICU 78.3 fixture cross-check failed: stdout={} stderr={}",
            String::from_utf8_lossy(&node_out.stdout),
            String::from_utf8_lossy(&node_out.stderr)
        );
    }

    // 2. Generate a Trout test driver directly from native-numbers-v1-vectors.json
    //    so every pinned fixture case executes in Trout on Cranelift and LLVM release.
    let scratch = NativeScratch::create().expect("scratch");
    let driver = scratch.join("test_pinned_vectors.tr");
    let gen_out = Command::new("python3")
        .arg("-c")
        .arg(
            r#"
import json, sys

vectors_path, out_path = sys.argv[1], sys.argv[2]
data = json.load(open(vectors_path, encoding="utf-8"))

def tr_str(s: str) -> str:
    out = ['"']
    for ch in s:
        cp = ord(ch)
        if ch == '\\':
            out.append('\\\\')
        elif ch == '"':
            out.append('\\"')
        elif 0x20 <= cp <= 0x7E:
            out.append(ch)
        else:
            out.append(f'\\u{{{cp:04x}}}')
    out.append('"')
    return ''.join(out)

rm_map = {
    "half_even": "provider::RoundHalfEven",
    "half_expand": "provider::RoundHalfExpand",
    "floor": "provider::RoundFloor",
    "ceil": "provider::RoundCeil",
    "trunc": "provider::RoundTrunc",
}
grp_map = {
    "auto": "provider::GroupingAuto",
    "always": "provider::GroupingAlways",
    "never": "provider::GroupingNever",
    "min2": "provider::GroupingMin2",
}

lines = [
    "use std::i18n",
    "use std::i18n::native",
    "use std::i18n::native_data",
    "use std::i18n::provider",
    "",
    "fn load_nat() -> native::NativeProvider {",
    "    let bundle = match native::load_bundle(native_data::default_bundle_raw(), i18n::current_contract_version()) {",
    "        Ok(b) => b,",
    "        Err(_) => {",
    "            assert(false)",
    "            return native::native_provider_disabled()",
    "        },",
    "    }",
    "    match native::native_provider(bundle) {",
    "        Ok(n) => n,",
    "        Err(_) => {",
    "            assert(false)",
    "            native::native_provider_disabled()",
    "        },",
    "    }",
    "}",
    "",
    "@test",
    "fn pinned_decimal_vectors_match() {",
    "    pool p = StackPool::fixed(32768)",
    "    let nat = load_nat()",
]

for c in data["decimal_cases"]:
    lines.extend([
        "    {",
        f"        let amt = match i18n::parse_decimal({tr_str(c['input'])}) {{ Ok(d) => d, Err(_) => {{ assert(false); return }} }}",
        "        let mut opts = i18n::default_decimal_options()",
        f"        opts.min_fraction_digits = {c['min_frac']} as u8",
        f"        opts.max_fraction_digits = {c['max_frac']} as u8",
        f"        opts.rounding = {rm_map[c['rounding']]}",
        f"        opts.grouping = {grp_map[c['grouping']]}",
        f"        let got = match nat.format_decimal(mut p, {tr_str(c['locale'])}, amt, opts) {{ Ok(s) => s, Err(_) => {{ assert(false); return }} }}",
        f"        assert_eq(got, {tr_str(c['expected'])})",
        f"        let measured = match native::measure_decimal(nat, {tr_str(c['locale'])}, amt, opts) {{ Ok(n) => n, Err(_) => {{ assert(false); return }} }}",
        "        assert_eq(measured, got.len)",
        "    }",
    ])

lines.extend([
    "}",
    "",
    "@test",
    "fn pinned_currency_vectors_match() {",
    "    pool p = StackPool::fixed(32768)",
    "    let nat = load_nat()",
])

for c in data["currency_cases"]:
    lines.extend([
        "    {",
        f"        let amt = match i18n::parse_decimal({tr_str(c['input'])}) {{ Ok(d) => d, Err(_) => {{ assert(false); return }} }}",
        f"        let money = match i18n::currency_amount(amt, {tr_str(c['currency'])}) {{ Ok(m) => m, Err(_) => {{ assert(false); return }} }}",
        "        let mut opts = i18n::default_currency_options()",
        f"        opts.decimal.rounding = {rm_map[c['rounding']]}",
        f"        let got = match nat.format_currency(mut p, {tr_str(c['locale'])}, money, opts) {{ Ok(s) => s, Err(_) => {{ assert(false); return }} }}",
        f"        assert_eq(got, {tr_str(c['expected'])})",
        f"        let measured = match native::measure_currency(nat, {tr_str(c['locale'])}, money, opts) {{ Ok(n) => n, Err(_) => {{ assert(false); return }} }}",
        "        assert_eq(measured, got.len)",
        "    }",
    ])

lines.extend([
    "}",
    "",
    "@test",
    "fn pinned_plural_and_display_rounding_vectors_match() {",
    "    pool p = StackPool::fixed(32768)",
    "    let nat = load_nat()",
])

for c in data["plural_cases"]:
    lines.extend([
        "    {",
        f"        let ops = match i18n::parse_plural_operands({tr_str(c['input'])}) {{ Ok(o) => o, Err(_) => {{ assert(false); return }} }}",
        f"        let cat = match nat.select_plural({tr_str(c['locale'])}, provider::Cardinal, ops) {{ Ok(k) => k, Err(_) => {{ assert(false); return }} }}",
        f"        assert_eq(i18n::plural_category_name(cat), {tr_str(c['expected'])})",
        "    }",
    ])

for c in data["display_rounding_plural_cases"]:
    lines.extend([
        "    {",
        f"        let amt = match i18n::parse_decimal({tr_str(c['input'])}) {{ Ok(d) => d, Err(_) => {{ assert(false); return }} }}",
        "        let mut opts = i18n::default_decimal_options()",
        f"        opts.min_fraction_digits = {c['min_frac']} as u8",
        f"        opts.max_fraction_digits = {c['max_frac']} as u8",
        f"        opts.rounding = {rm_map[c['rounding']]}",
        f"        let disp = match nat.format_decimal(mut p, {tr_str(c['locale'])}, amt, opts) {{ Ok(s) => s, Err(_) => {{ assert(false); return }} }}",
        f"        assert_eq(disp, {tr_str(c['expected_display'])})",
        f"        let cat = match native::select_plural_for_display[native::NativeProvider](nat, mut p, {tr_str(c['locale'])}, provider::Cardinal, amt, opts) {{ Ok(k) => k, Err(_) => {{ assert(false); return }} }}",
        f"        assert_eq(i18n::plural_category_name(cat), {tr_str(c['expected_plural'])})",
        "    }",
    ])

lines.append("}")
with open(out_path, "w", encoding="utf-8") as f:
    f.write("\n".join(lines) + "\n")
"#,
        )
        .arg(&vectors_path)
        .arg(&driver)
        .output()
        .expect("generate pinned vector Trout driver");
    assert!(
        gen_out.status.success(),
        "failed to generate driver: {}",
        String::from_utf8_lossy(&gen_out.stderr)
    );

    // 3. Execute on Cranelift (under conflicting host LC_ALL/TZ values to prove
    //    complete host-locale independence) and on LLVM release.
    for (args, lc_all, tz) in [
        (vec!["test", "--backend", "cranelift"], "C", "UTC"),
        (
            vec!["test", "--backend", "cranelift"],
            "fr_FR.UTF-8",
            "Asia/Tokyo",
        ),
        (vec!["test", "--release"], "C", "America/New_York"),
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .env("LC_ALL", lc_all)
            .env("LANG", lc_all)
            .env("TZ", tz)
            .args(&args)
            .arg(&driver)
            .output()
            .expect("run trout test on pinned vectors");
        assert!(
            out.status.success(),
            "pinned vector test failed ({args:?}, LC_ALL={lc_all}, TZ={tz}): stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn compiled_i18n_catalog_runs_unchanged_with_stub_and_native_providers() {
    let root = repo_root();
    let scratch = NativeScratch::create().expect("scratch");
    let manifest = root.join("crates/trout-cli/tests/fixtures/i18n/page/catalogs.json");
    let compiled_mod = scratch.join("order_page.tr");

    // Compile the #298 catalog once into order_page.tr.
    let compile_out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["i18n", "compile"])
        .arg(&manifest)
        .args(["-o"])
        .arg(&compiled_mod)
        .output()
        .expect("trout i18n compile");
    assert!(
        compile_out.status.success(),
        "catalog compile failed: stdout={} stderr={}",
        String::from_utf8_lossy(&compile_out.stdout),
        String::from_utf8_lossy(&compile_out.stderr)
    );

    let driver = scratch.join("test_catalog_swap.tr");
    fs::write(
        &driver,
        r#"
use order_page
use std::i18n
use std::i18n::native
use std::i18n::native_data

fn render_order[P: i18n::LocaleProvider](prov: P, mut p: @stack, locale: Str, count_s: Str, price_s: Str, currency: Str) -> Result[Str, i18n::I18nError] @p ! Alloc(p) {
    let count = i18n::parse_decimal(count_s)?
    let amt = i18n::parse_decimal(price_s)?
    let total = i18n::currency_amount(amt, currency)?
    let rendered = order_page::msg_order_summary[P](mut p, prov, locale, count, total)?
    Ok(rendered.text)
}

@test
fn same_compiled_catalog_renders_identically_under_stub_and_native_providers() {
    pool p = StackPool::fixed(32768)
    let stub = i18n::stub_provider()
    let bundle = match native::load_bundle(native_data::default_bundle_raw(), i18n::current_contract_version()) {
        Ok(b) => b,
        Err(_) => {
            assert(false)
            return
        },
    }
    let nat = match native::native_provider(bundle) {
        Ok(n) => n,
        Err(_) => {
            assert(false)
            return
        },
    }

    // 1. StubProvider through the exact compiled catalog binding.
    let stub_en = match render_order[i18n::StubProvider](stub, mut p, "en-US", "1", "1234.50", "USD") {
        Ok(s) => s,
        Err(_) => { assert(false); return },
    }
    assert_eq(stub_en, "1 item — Total: $1,234.50")

    let stub_fr = match render_order[i18n::StubProvider](stub, mut p, "fr-FR", "2", "1234.50", "EUR") {
        Ok(s) => s,
        Err(_) => { assert(false); return },
    }
    assert_eq(stub_fr, "2 articles — Total : 1 234,50 EUR")

    // 2. NativeProvider through the EXACT SAME compiled catalog binding — zero changes!
    // English: 1 -> one, 1.0 -> other, 2 -> other.
    let nat_en_1 = match render_order[native::NativeProvider](nat, mut p, "en-US", "1", "1234.50", "USD") {
        Ok(s) => s,
        Err(_) => { assert(false); return },
    }
    assert_eq(nat_en_1, "1 item — Total: $1,234.50")

    let nat_en_2 = match render_order[native::NativeProvider](nat, mut p, "en-US", "2", "1234.50", "USD") {
        Ok(s) => s,
        Err(_) => { assert(false); return },
    }
    assert_eq(nat_en_2, "2 items — Total: $1,234.50")

    // French: 0 -> one, 1 -> one, 2 -> other; NNBSP grouping + NBSP EUR symbol.
    let nat_fr_0 = match render_order[native::NativeProvider](nat, mut p, "fr-FR", "0", "1234.50", "EUR") {
        Ok(s) => s,
        Err(_) => { assert(false); return },
    }
    assert_eq(nat_fr_0, "0 article — Total : 1\u{202f}234,50\u{00a0}€")

    let nat_fr_2 = match render_order[native::NativeProvider](nat, mut p, "fr-FR", "2", "1234.50", "EUR") {
        Ok(s) => s,
        Err(_) => { assert(false); return },
    }
    assert_eq(nat_fr_2, "2 articles — Total : 1\u{202f}234,50\u{00a0}€")

    // Arabic: all 6 plural categories (zero/one/two/few/many/other) + Arabic-Indic digits + EGP.
    let nat_ar_0 = match render_order[native::NativeProvider](nat, mut p, "ar-EG", "0", "1234.50", "EGP") {
        Ok(s) => s,
        Err(_) => { assert(false); return },
    }
    assert_eq(nat_ar_0, "لا توجد عناصر (٠) — الإجمالي: \u{200f}١٬٢٣٤٫٥٠\u{00a0}ج.م.\u{200f}")

    let nat_ar_2 = match render_order[native::NativeProvider](nat, mut p, "ar-EG", "2", "1234.50", "EGP") {
        Ok(s) => s,
        Err(_) => { assert(false); return },
    }
    assert_eq(nat_ar_2, "عنصران (٢) — الإجمالي: \u{200f}١٬٢٣٤٫٥٠\u{00a0}ج.م.\u{200f}")

    let nat_ar_5 = match render_order[native::NativeProvider](nat, mut p, "ar-EG", "5", "1234.50", "EGP") {
        Ok(s) => s,
        Err(_) => { assert(false); return },
    }
    assert_eq(nat_ar_5, "٥ عناصر — الإجمالي: \u{200f}١٬٢٣٤٫٥٠\u{00a0}ج.م.\u{200f}")

    let nat_ar_11 = match render_order[native::NativeProvider](nat, mut p, "ar-EG", "11", "1234.50", "EGP") {
        Ok(s) => s,
        Err(_) => { assert(false); return },
    }
    assert_eq(nat_ar_11, "١١ عنصرًا — الإجمالي: \u{200f}١٬٢٣٤٫٥٠\u{00a0}ج.م.\u{200f}")

    let nat_ar_100 = match render_order[native::NativeProvider](nat, mut p, "ar-EG", "100", "1234.50", "EGP") {
        Ok(s) => s,
        Err(_) => { assert(false); return },
    }
    assert_eq(nat_ar_100, "١٠٠ عنصر — الإجمالي: \u{200f}١٬٢٣٤٫٥٠\u{00a0}ج.م.\u{200f}")

    // Polish: 1 -> one, 2 -> few, 5 -> many, 1.5 -> other; min2 grouping (1234 vs 12 345).
    let nat_pl_1 = match render_order[native::NativeProvider](nat, mut p, "pl-PL", "1", "1234.50", "PLN") {
        Ok(s) => s,
        Err(_) => { assert(false); return },
    }
    assert_eq(nat_pl_1, "1 produkt — Razem: 1234,50\u{00a0}zł")

    let nat_pl_2 = match render_order[native::NativeProvider](nat, mut p, "pl-PL", "2", "1234.50", "PLN") {
        Ok(s) => s,
        Err(_) => { assert(false); return },
    }
    assert_eq(nat_pl_2, "2 produkty — Razem: 1234,50\u{00a0}zł")

    let nat_pl_5 = match render_order[native::NativeProvider](nat, mut p, "pl-PL", "5", "12345.50", "PLN") {
        Ok(s) => s,
        Err(_) => { assert(false); return },
    }
    assert_eq(nat_pl_5, "5 produktów — Razem: 12\u{00a0}345,50\u{00a0}zł")

    let nat_pl_dec = match render_order[native::NativeProvider](nat, mut p, "pl-PL", "1.5", "1234.50", "PLN") {
        Ok(s) => s,
        Err(_) => { assert(false); return },
    }
    assert_eq(nat_pl_dec, "1,5 produktu — Razem: 1234,50\u{00a0}zł")

    // Japanese: other + 0-fraction JPY precision (12345 -> ￥12,345).
    let nat_ja = match render_order[native::NativeProvider](nat, mut p, "ja-JP", "3", "12345", "JPY") {
        Ok(s) => s,
        Err(_) => { assert(false); return },
    }
    assert_eq(nat_ja, "3 点 — 合計: ￥12,345")

    // Large integer (> 2^53) preserved verbatim in catalog `int` placeholder.
    let nat_ref = match order_page::msg_order_reference[native::NativeProvider](mut p, nat, "en-US", 9007199254740993) {
        Ok(r) => r.text,
        Err(_) => { assert(false); return },
    }
    assert_eq(nat_ref, "Order ID #9,007,199,254,740,993")
}
"#,
    )
    .expect("write test_catalog_swap.tr");

    for args in [
        vec!["test", "--backend", "cranelift"],
        vec!["test", "--release"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .args(&args)
            .arg(&driver)
            .output()
            .expect("run catalog swap test");
        assert!(
            out.status.success(),
            "catalog swap test failed ({args:?}): stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn bounded_buffer_contract_negative_zero_errors_and_std_fmt_wire_stability() {
    let scratch = NativeScratch::create().expect("scratch");
    let driver = scratch.join("test_buffer_and_policy.tr");
    fs::write(
        &driver,
        r#"
use std::fmt
use std::i18n
use std::i18n::native
use std::i18n::native_data
use std::i18n::provider

fn load_nat() -> native::NativeProvider {
    let bundle = match native::load_bundle(native_data::default_bundle_raw(), i18n::current_contract_version()) {
        Ok(b) => b,
        Err(_) => {
            assert(false)
            return native::native_provider_disabled()
        },
    }
    match native::native_provider(bundle) {
        Ok(n) => n,
        Err(_) => {
            assert(false)
            native::native_provider_disabled()
        },
    }
}

@test
fn measure_and_bounded_write_preserve_exact_fit_and_untouched_failure_contract() {
    pool p = StackPool::fixed(16384)
    let nat = load_nat()

    let amt = match i18n::parse_decimal("1234.50") { Ok(d) => d, Err(_) => { assert(false); return } }
    let money = match i18n::currency_amount(amt, "EUR") { Ok(m) => m, Err(_) => { assert(false); return } }
    let mut dec_opts = i18n::default_decimal_options()
    dec_opts.min_fraction_digits = 2 as u8
    dec_opts.max_fraction_digits = 2 as u8
    let cur_opts = i18n::default_currency_options()

    // 1. Measure matches formatted UTF-8 byte length for French currency ("1\u{202f}234,50\u{00a0}€").
    let needed_cur = match native::measure_currency(nat, "fr-FR", money, cur_opts) {
        Ok(n) => n,
        Err(_) => { assert(false); return },
    }
    let expected_cur = "1\u{202f}234,50\u{00a0}€"
    assert_eq(needed_cur, expected_cur.len)

    // 2. Exact-fit buffer (dst.len == needed) succeeds.
    let mut exact_buf = match Bytes::try_alloc(mut p, needed_cur, 90) {
        Ok(b) => b,
        Err(_) => { assert(false); return },
    }
    let w_exact = match native::format_currency_into(nat, "fr-FR", money, cur_opts, mut exact_buf) {
        Ok(n) => n,
        Err(_) => { assert(false); return },
    }
    assert_eq(w_exact, needed_cur)
    let exact_str = match Bytes::into_str_prefix(move exact_buf, w_exact) {
        Ok(s) => s,
        Err(_) => { assert(false); return },
    }
    assert_eq(exact_str, expected_cur)

    // 3. Larger buffer writes exact prefix and leaves trailing sentinel bytes (0x5A = 90) untouched.
    let mut big_buf = match Bytes::try_alloc(mut p, needed_cur + 8, 90) {
        Ok(b) => b,
        Err(_) => { assert(false); return },
    }
    let w_big = match native::format_currency_into(nat, "fr-FR", money, cur_opts, mut big_buf) {
        Ok(n) => n,
        Err(_) => { assert(false); return },
    }
    assert_eq(w_big, needed_cur)
    for k in needed_cur..(needed_cur + 8) {
        assert_eq(core::octet(big_buf, k), 90)
    }

    // 4. Insufficient buffer (needed - 1) fails closed with BufferTooSmall AND leaves dst 100% untouched.
    let mut short_buf = match Bytes::try_alloc(mut p, needed_cur - 1, 90) {
        Ok(b) => b,
        Err(_) => { assert(false); return },
    }
    assert(match native::format_currency_into(nat, "fr-FR", money, cur_opts, mut short_buf) {
        Err(provider::BufferTooSmall) => true,
        _ => false,
    })
    for k in 0..(needed_cur - 1) {
        assert_eq(core::octet(short_buf, k), 90)
    }

    // 5. Same exact-fit & BufferTooSmall contract for format_decimal_into.
    let needed_dec = match native::measure_decimal(nat, "fr-FR", amt, dec_opts) {
        Ok(n) => n,
        Err(_) => { assert(false); return },
    }
    let expected_dec = "1\u{202f}234,50"
    assert_eq(needed_dec, expected_dec.len)
    let mut short_dec = match Bytes::try_alloc(mut p, needed_dec - 1, 77) {
        Ok(b) => b,
        Err(_) => { assert(false); return },
    }
    assert(match native::format_decimal_into(nat, "fr-FR", amt, dec_opts, mut short_dec) {
        Err(provider::BufferTooSmall) => true,
        _ => false,
    })
    for k in 0..(needed_dec - 1) {
        assert_eq(core::octet(short_dec, k), 77)
    }

    // 6. Tight StackPool fails closed with PoolExhausted.
    pool tiny = StackPool::fixed(4)
    assert(match nat.format_currency(mut tiny, "fr-FR", money, cur_opts) {
        Err(provider::PoolExhausted) => true,
        _ => false,
    })
}

@test
fn negative_zero_sign_display_non_finite_and_typed_option_errors() {
    pool p = StackPool::fixed(16384)
    let nat = load_nat()

    // Negative zero policies: -0.001 rounded to 2dp.
    let neg_tiny = match i18n::parse_decimal("-0.001") { Ok(d) => d, Err(_) => { assert(false); return } }
    let mut opts = i18n::default_decimal_options()
    opts.min_fraction_digits = 2 as u8
    opts.max_fraction_digits = 2 as u8
    opts.grouping = provider::GroupingNever

    let mut b_pres = match Bytes::try_alloc(mut p, 16, 0) { Ok(b) => b, Err(_) => { assert(false); return } }
    let n_pres = match native::format_decimal_into_with_policy(nat, "en-US", neg_tiny, opts, native::NegZeroPreserveSign, mut b_pres) {
        Ok(n) => n,
        Err(_) => { assert(false); return },
    }
    let s_pres = match Bytes::into_str_prefix(move b_pres, n_pres) { Ok(s) => s, Err(_) => { assert(false); return } }
    assert_eq(s_pres, "-0.00")

    let mut b_norm = match Bytes::try_alloc(mut p, 16, 0) { Ok(b) => b, Err(_) => { assert(false); return } }
    let n_norm = match native::format_decimal_into_with_policy(nat, "en-US", neg_tiny, opts, native::NegZeroNormalizeToZero, mut b_norm) {
        Ok(n) => n,
        Err(_) => { assert(false); return },
    }
    let s_norm = match Bytes::into_str_prefix(move b_norm, n_norm) { Ok(s) => s, Err(_) => { assert(false); return } }
    assert_eq(s_norm, "0.00")

    // SignDisplay::SignExceptZero suppresses sign on zero, shows '+' on positive.
    opts.sign_display = provider::SignExceptZero
    let s_ez = match nat.format_decimal(mut p, "en-US", neg_tiny, opts) { Ok(s) => s, Err(_) => { assert(false); return } }
    assert_eq(s_ez, "0.00")
    let pos_val = match i18n::parse_decimal("12.5") { Ok(d) => d, Err(_) => { assert(false); return } }
    let s_pos = match nat.format_decimal(mut p, "en-US", pos_val, opts) { Ok(s) => s, Err(_) => { assert(false); return } }
    assert_eq(s_pos, "+12.50")

    // CurrencyCode display applies CLDR currencySpacing NBSP.
    let usd_money = match i18n::currency_amount(pos_val, "USD") { Ok(m) => m, Err(_) => { assert(false); return } }
    let mut code_opts = i18n::default_currency_options()
    code_opts.display = provider::CurrencyCode
    let s_usd_code = match nat.format_currency(mut p, "en-US", usd_money, code_opts) { Ok(s) => s, Err(_) => { assert(false); return } }
    assert_eq(s_usd_code, "USD\u{00a0}12.50")

    // Non-finite f64 inputs rejected deterministically with InvalidDecimal.
    let nan_val = 0.0 / 0.0
    let inf_val = 1.0 / 0.0
    let ninf_val = -1.0 / 0.0
    assert(match native::validate_finite_f64(nan_val) { Err(provider::InvalidDecimal) => true, _ => false })
    assert(match native::validate_finite_f64(inf_val) { Err(provider::InvalidDecimal) => true, _ => false })
    assert(match native::validate_finite_f64(ninf_val) { Err(provider::InvalidDecimal) => true, _ => false })
    assert(match native::validate_finite_f64(42.5) { Ok(v) => v == 42.5, Err(_) => false })

    // Unsupported currency code -> MissingData; invalid code -> InvalidCurrencyCode; CurrencyName -> UnsupportedFeature.
    let xxx_money = match i18n::currency_amount(pos_val, "XXX") { Ok(m) => m, Err(_) => { assert(false); return } }
    assert(match nat.format_currency(mut p, "en-US", xxx_money, i18n::default_currency_options()) {
        Err(provider::MissingData) => true,
        _ => false,
    })
    let bad_money = provider::CurrencyAmount { amount: pos_val, currency_code: "us" }
    assert(match nat.format_currency(mut p, "en-US", bad_money, i18n::default_currency_options()) {
        Err(provider::InvalidCurrencyCode) => true,
        _ => false,
    })
    let mut name_opts = i18n::default_currency_options()
    name_opts.display = provider::CurrencyName
    assert(match nat.format_currency(mut p, "en-US", usd_money, name_opts) {
        Err(provider::UnsupportedFeature) => true,
        _ => false,
    })

    // Invalid option bounds -> InvalidInput; excessive scale exponent -> InvalidDecimal; Ordinal -> UnsupportedFeature.
    let mut bad_frac = i18n::default_decimal_options()
    bad_frac.min_fraction_digits = 5 as u8
    bad_frac.max_fraction_digits = 2 as u8
    assert(match nat.format_decimal(mut p, "en-US", pos_val, bad_frac) { Err(provider::InvalidInput) => true, _ => false })

    let mut huge_frac = i18n::default_decimal_options()
    huge_frac.max_fraction_digits = 19 as u8
    assert(match nat.format_decimal(mut p, "en-US", pos_val, huge_frac) { Err(provider::InvalidInput) => true, _ => false })

    let mut bad_ns = i18n::default_decimal_options()
    bad_ns.numbering_system = "beng"
    assert(match nat.format_decimal(mut p, "en-US", pos_val, bad_ns) { Err(provider::UnsupportedFeature) => true, _ => false })

    let huge_exp = provider::DecimalAmount { negative: false, integer_digits: "1", fraction_digits: "", exponent: 33 }
    assert(match nat.format_decimal(mut p, "en-US", huge_exp, i18n::default_decimal_options()) { Err(provider::InvalidDecimal) => true, _ => false })

    let ops1 = match i18n::parse_plural_operands("1") { Ok(o) => o, Err(_) => { assert(false); return } }
    assert(match nat.select_plural("en-US", provider::Ordinal, ops1) { Err(provider::UnsupportedFeature) => true, _ => false })

    // Existing std::fmt locale-independent ASCII wire format bytes remain completely unchanged.
    let wire_i = match fmt::format_i64(mut p, -9007199254740993) { Ok(s) => s, Err(_) => { assert(false); return } }
    assert_eq(wire_i, "-9007199254740993")
    let wire_u = match fmt::format_u64(mut p, 123456789 as u64) { Ok(s) => s, Err(_) => { assert(false); return } }
    assert_eq(wire_u, "123456789")
    let wire_h = match fmt::format_hex(mut p, 0xdeadbeef as u64) { Ok(s) => s, Err(_) => { assert(false); return } }
    assert_eq(wire_h, "deadbeef")
    let wire_f = match fmt::format_f64(mut p, 1234.5) { Ok(s) => s, Err(_) => { assert(false); return } }
    assert_eq(wire_f, "1234.5")
}
"#,
    )
    .expect("write test_buffer_and_policy.tr");

    for args in [
        vec!["test", "--backend", "cranelift"],
        vec!["test", "--release"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .args(&args)
            .arg(&driver)
            .output()
            .expect("run buffer and policy test");
        assert!(
            out.status.success(),
            "buffer/policy test failed ({args:?}): stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
