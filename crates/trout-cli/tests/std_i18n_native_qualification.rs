//! Cumulative qualification tests for #306 (N06 · P1 / #294):
//! - Host-vs-native exact-byte parity across `#299`'s `host-intl-v1-vectors.json`
//!   and `#298`'s compiled `page/catalogs.json` (preserving NNBSP, NBSP, Arabic-Indic
//!   digits, and RTL bidi controls verbatim — never normalizing them away).
//! - Positive, fallback, and unsupported-operation coverage for every approved locale
//!   (`en-US`, `fr-FR`, `tr-TR`, `ar-EG`, `pl-PL`, `ja-JP`) plus bounded cache growth
//!   enforcement (`DatePatternCache` cap `<= 8`).
//! - Offline CLDR + tzdb refresh, changed-spacing detection, sort-key invalidation
//!   across data versions (`48.0` vs `48.1-sim`), incompatible schema rejection
//!   (`TRLD1` v2 / `TRTZ1` v2 / truncated / bad checksum), and exact SHA-256 rollback.
//! - Multi-locale/multi-zone showcase execution across Cranelift (under conflicting
//!   `LC_ALL`/`TZ`) and LLVM `--release`, plus full `ci/check_i18n_native_qualification.py`
//!   verification (including portable `#292`-only zero-native-linkage check).

use std::{fs, path::PathBuf, process::Command};
use trout_llvm::NativeScratch;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn node_available() -> bool {
    Command::new("node")
        .arg("-v")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn escape_trout_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_ascii() && !c.is_ascii_control() => out.push(c),
            c => out.push_str(&format!("\\u{{{:04x}}}", c as u32)),
        }
    }
    out
}

#[test]
fn host_vs_native_exact_byte_parity_across_299_fixture_and_298_catalog() {
    let root = repo_root();
    let scratch = NativeScratch::create().expect("scratch");
    let vectors_path = root.join("crates/trout-cli/tests/fixtures/i18n/host-intl-v1-vectors.json");
    let catalog_manifest = root.join("crates/trout-cli/tests/fixtures/i18n/page/catalogs.json");
    let compiled_catalog = scratch.join("order_page.tr");

    // 1. Compile #298 page/catalogs.json into order_page.tr.
    let bin = env!("CARGO_BIN_EXE_trout");
    let comp = Command::new(bin)
        .args(["i18n", "compile", "-o"])
        .arg(&compiled_catalog)
        .arg(&catalog_manifest)
        .output()
        .expect("compile page catalog");
    assert!(
        comp.status.success(),
        "trout i18n compile failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&comp.stdout),
        String::from_utf8_lossy(&comp.stderr)
    );

    // 2. Run a Trout program formatting EVERY host-intl-v1-vectors.json page_case +
    //    dst_boundary_case through NativeProvider + compiled #298 order_page catalog
    //    and emitting exact UTF-8 lines for byte-for-byte comparison against Node #299.
    let driver = scratch.join("native_parity_driver.tr");
    let gen_driver = Command::new("python3")
        .arg("-c")
        .arg(
            r#"
import datetime, json, sys

vec = json.load(open(sys.argv[1], encoding="utf-8"))
out_path = sys.argv[2]

def tr_str(s):
    out = ['"']
    for ch in s:
        cp = ord(ch)
        if ch == '\\':
            out.append('\\\\')
        elif ch == '"':
            out.append('\\"')
        elif ch == '\n':
            out.append('\\n')
        elif 0x20 <= cp <= 0x7E:
            out.append(ch)
        else:
            out.append(f'\\u{{{cp:04x}}}')
    out.append('"')
    return ''.join(out)

def epoch_secs(iso):
    dt = datetime.datetime.fromisoformat(iso.replace("Z", "+00:00"))
    return int(dt.timestamp())

lines = [
    "use order_page",
    "use std::i18n",
    "use std::i18n::native",
    "use std::i18n::native_data",
    "use std::i18n::provider",
    "use std::i18n::tz",
    "use std::i18n::tz_data",
    "use std::time",
    "",
    "fn main() -> i64 ! IO {",
    "    let cldr = match native::load_bundle(native_data::default_bundle_raw(), i18n::current_contract_version()) {",
    "        Ok(b) => b,",
    "        Err(_) => return 1,",
    "    }",
    "    let tzb = match tz::load_bundle(tz_data::default_tz_bundle_raw()) {",
    "        Ok(b) => b,",
    "        Err(_) => return 2,",
    "    }",
    "    let prov = match native::native_provider_with_tz(cldr, tz::tz_provider(tzb)) {",
    "        Ok(p) => p,",
    "        Err(_) => return 3,",
    "    }",
    "    let mut dopts = provider::default_date_options()",
    "    dopts.date_style = provider::DateStyleMedium",
    "    dopts.time_style = provider::TimeStyleLong",
    "    dopts.time_zone_name = provider::TzNameNone",
    "    let mut dec_opts = i18n::default_decimal_options()",
    "    dec_opts.grouping = provider::GroupingNever",
]

for c in vec["page_cases"]:
    cid = tr_str(c["id"])
    loc = tr_str(c["locale"])
    tz_id = tr_str(c["time_zone"])
    curr = tr_str(c["currency"])
    amt = tr_str(c["amount_decimal"])
    cnt = tr_str(c["count"])
    oid = tr_str(c["order_id_i64"])
    oid_int = int(c["order_id_i64"])
    secs = epoch_secs(c["utc_instant"])
    lines.append("    if true {")
    lines.append("        pool p = StackPool::fixed(16384)")
    lines.append(f"        let inst = time::SystemTime {{ secs: {secs}, nanos: 0 }}")
    lines.append(f"        let d = match native::format_instant(prov, mut p, {loc}, inst, {tz_id}, dopts) {{ Ok(r) => r.text, Err(_) => return 10 }}")
    lines.append(f"        let a = match i18n::parse_decimal({amt}) {{ Ok(v) => v, Err(_) => return 11 }}")
    lines.append(f"        let m = match i18n::currency_amount(a, {curr}) {{ Ok(v) => v, Err(_) => return 12 }}")
    lines.append(f"        let cstr = match prov.format_currency(mut p, {loc}, m, i18n::default_currency_options()) {{ Ok(s) => s, Err(_) => return 13 }}")
    lines.append(f"        let odec = match i18n::parse_decimal({oid}) {{ Ok(v) => v, Err(_) => return 14 }}")
    lines.append(f"        let rstr = match prov.format_decimal(mut p, {loc}, odec, dec_opts) {{ Ok(s) => s, Err(_) => return 15 }}")
    lines.append(f"        let cdec = match i18n::parse_decimal({cnt}) {{ Ok(v) => v, Err(_) => return 16 }}")
    lines.append(f"        let pops = match i18n::parse_plural_operands({cnt}) {{ Ok(v) => v, Err(_) => return 17 }}")
    lines.append(f"        let pcat = match prov.select_plural({loc}, provider::Cardinal, pops) {{ Ok(v) => i18n::plural_category_name(v), Err(_) => return 18 }}")
    lines.append(f"        let msg_sum = match order_page::msg_order_summary[native::NativeProvider](mut p, prov, {loc}, cdec, m) {{ Ok(r) => r.text, Err(_) => return 19 }}")
    lines.append(f"        let msg_ref = match order_page::msg_order_reference[native::NativeProvider](mut p, prov, {loc}, {oid_int}) {{ Ok(r) => r.text, Err(_) => return 20 }}")
    lines.append(f"        println(\"PAGE|{c['id']}|DATE\")")
    lines.append("        println(d)")
    lines.append(f"        println(\"PAGE|{c['id']}|CURR\")")
    lines.append("        println(cstr)")
    lines.append(f"        println(\"PAGE|{c['id']}|REF\")")
    lines.append("        println(rstr)")
    lines.append(f"        println(\"PAGE|{c['id']}|PLUR\")")
    lines.append("        println(pcat)")
    lines.append(f"        println(\"PAGE|{c['id']}|CAT_SUM\")")
    lines.append("        println(msg_sum)")
    lines.append(f"        println(\"PAGE|{c['id']}|CAT_REF\")")
    lines.append("        println(msg_ref)")
    lines.append("    }")

for d in vec["dst_boundary_cases"]:
    loc = tr_str(d["locale"])
    tz_id = tr_str(d["time_zone"])
    for phase in ("before_utc", "after_utc"):
        secs = epoch_secs(d[phase])
        lines.append("    if true {")
        lines.append("        pool p = StackPool::fixed(8192)")
        lines.append(f"        let inst = time::SystemTime {{ secs: {secs}, nanos: 0 }}")
        lines.append(f"        let ds = match native::format_instant(prov, mut p, {loc}, inst, {tz_id}, dopts) {{ Ok(r) => r.text, Err(_) => return 21 }}")
        lines.append(f"        println(\"DST|{d['id']}:{phase}\")")
        lines.append("        println(ds)")
        lines.append("    }")

lines.append("    0")
lines.append("}")
open(out_path, "w", encoding="utf-8").write("\n".join(lines) + "\n")
"#,
        )
        .arg(&vectors_path)
        .arg(&driver)
        .output()
        .expect("generate parity driver");
    assert!(
        gen_driver.status.success(),
        "parity driver generation failed: {}",
        String::from_utf8_lossy(&gen_driver.stderr)
    );

    let run_native = Command::new(bin)
        .args(["run", "--backend", "cranelift"])
        .arg(&driver)
        .env("LC_ALL", "de_DE.UTF-8")
        .env("TZ", "Pacific/Auckland")
        .output()
        .expect("run native parity driver");
    assert!(
        run_native.status.success(),
        "native parity driver failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&run_native.stdout),
        String::from_utf8_lossy(&run_native.stderr)
    );
    let native_stdout = String::from_utf8(run_native.stdout).expect("utf8 native output");

    // 3. Compare exact bytes (no spacing or bidi normalization!) against Node #299 host Intl adapter!
    if node_available() {
        let native_out_file = scratch.join("native_parity_out.txt");
        fs::write(&native_out_file, &native_stdout).expect("write native parity out");
        let node_cmp = Command::new("node")
            .arg("--input-type=module")
            .arg("-e")
            .arg(
                r#"
import fs from "node:fs";
import path from "node:path";
import { pathToFileURL } from "node:url";

const root = process.argv[1];
const vecPath = process.argv[2];
const nativeOutPath = process.argv[3];

const mod = await import(pathToFileURL(path.join(root, "web/trout-i18n-intl.mjs")).href);
const adapter = mod.createHostIntlAdapter();
const vec = JSON.parse(fs.readFileSync(vecPath, "utf8"));
const catDir = path.dirname(path.join(path.dirname(vecPath), vec.catalog_manifest));
const lines = fs.readFileSync(nativeOutPath, "utf8").trimEnd().split("\n");
const got = new Map();
for (let i = 0; i + 1 < lines.length; i += 2) {
  const hdr = lines[i].split("|");
  const val = lines[i + 1];
  if (hdr[0] === "PAGE") {
    got.set(`${hdr[1]}:${hdr[2]}`, val);
  } else if (hdr[0] === "DST") {
    got.set(`DST:${hdr[1]}`, val);
  }
}

for (const c of vec.page_cases) {
  const ctx = adapter.createRequestContext({
    locale: c.locale,
    timeZone: c.time_zone,
    calendar: c.calendar,
    numberingSystem: c.numbering_system,
  });
  const hostDate = adapter.formatDate(ctx, c.utc_instant);
  const hostCurr = adapter.formatCurrency(ctx, c.amount_decimal, c.currency);
  const hostRef = new Intl.NumberFormat(c.locale, {
    useGrouping: false,
    numberingSystem: c.numbering_system,
  }).format(BigInt(c.order_id_i64));
  const hostPlur = adapter.selectPlural(ctx, "cardinal", c.count);

  // EXACT byte-for-byte comparison (preserving U+202F, U+00A0, U+200F, Arabic-Indic digits).
  for (const [k, hostVal] of [
    ["DATE", hostDate],
    ["CURR", hostCurr],
    ["REF", hostRef],
    ["PLUR", hostPlur],
  ]) {
    const natVal = got.get(`${c.id}:${k}`);
    if (natVal !== hostVal) {
      console.error(`EXACT PARITY MISMATCH ${c.id} ${k}: native=${JSON.stringify(natVal)} !== host=${JSON.stringify(hostVal)}`);
      process.exit(1);
    }
  }

  // Verify compiled #298 catalog rendered messages match host-rendered catalog template exactly!
  const locCat = JSON.parse(fs.readFileSync(path.join(catDir, `${c.locale}.json`), "utf8"));
  const hostCountFmt = new Intl.NumberFormat(c.locale, { numberingSystem: c.numbering_system }).format(Number(c.count));
  const sumCases = locCat.messages["order.summary"].plural.cases;
  const expectedSum = (sumCases[hostPlur] ?? sumCases.other)
    .replace("{count}", hostCountFmt)
    .replace("{total}", hostCurr);
  const natSum = got.get(`${c.id}:CAT_SUM`);
  if (natSum !== expectedSum) {
    console.error(`CATALOG order.summary MISMATCH ${c.id}: native=${JSON.stringify(natSum)} !== host=${JSON.stringify(expectedSum)}`);
    process.exit(1);
  }
  const hostGroupedRef = new Intl.NumberFormat(c.locale, {
    maximumFractionDigits: 0,
    numberingSystem: c.numbering_system,
  }).format(BigInt(c.order_id_i64));
  const expectedRef = locCat.messages["order.reference"].text.replace("{order_id}", hostGroupedRef);
  const natRef = got.get(`${c.id}:CAT_REF`);
  if (natRef !== expectedRef) {
    console.error(`CATALOG order.reference MISMATCH ${c.id}: native=${JSON.stringify(natRef)} !== host=${JSON.stringify(expectedRef)}`);
    process.exit(1);
  }
}

for (const d of vec.dst_boundary_cases) {
  const ctx = adapter.createRequestContext({
    locale: d.locale,
    timeZone: d.time_zone,
    calendar: "gregory",
  });
  for (const phase of ["before_utc", "after_utc"]) {
    const hostDst = adapter.formatDate(ctx, d[phase]);
    const natDst = got.get(`DST:${d.id}:${phase}`);
    if (natDst !== hostDst) {
      console.error(`DST PARITY MISMATCH ${d.id} ${phase}: native=${JSON.stringify(natDst)} !== host=${JSON.stringify(hostDst)}`);
      process.exit(1);
    }
  }
}
"#,
            )
            .arg(&root)
            .arg(&vectors_path)
            .arg(&native_out_file)
            .output()
            .expect("node host-vs-native parity check");
        assert!(
            node_cmp.status.success(),
            "host-vs-native exact byte parity failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&node_cmp.stdout),
            String::from_utf8_lossy(&node_cmp.stderr)
        );
    }
}

#[test]
fn all_six_approved_locales_positive_fallback_unsupported_and_bounded_cache() {
    let scratch = NativeScratch::create().expect("scratch");
    let driver = scratch.join("test_six_locale_matrix.tr");

    let src = r#"
use std::i18n
use std::i18n::native
use std::i18n::native_data
use std::i18n::provider
use std::i18n::tz
use std::i18n::tz_data
use std::slice
use std::time

fn load_full() -> Result[native::NativeProvider, provider::I18nError] {
    let cldr = native::load_bundle(native_data::default_bundle_raw(), i18n::current_contract_version())?
    let tzb = match tz::load_bundle(tz_data::default_tz_bundle_raw()) {
        Ok(b) => b,
        Err(_) => return Err(provider::MissingData),
    }
    native::native_provider_with_tz(cldr, tz::tz_provider(tzb))
}

fn check_locale_matrix(prov: native::NativeProvider, locale: Str, currency: Str, zone: Str) {
    pool p = StackPool::fixed(16384)
    let inst = time::SystemTime { secs: 1772955005, nanos: 0 }

    // 1. Positive cases: decimal, currency, plural, date, casing, collation + sort key.
    let amt = match i18n::parse_decimal("1234.50") { Ok(v) => v, Err(_) => { assert(false); return } }
    let money = match i18n::currency_amount(amt, currency) { Ok(v) => v, Err(_) => { assert(false); return } }
    assert(match prov.format_decimal(mut p, locale, amt, i18n::default_decimal_options()) { Ok(s) => s.len > 0, Err(_) => false })
    assert(match prov.format_currency(mut p, locale, money, i18n::default_currency_options()) { Ok(s) => s.len > 0, Err(_) => false })
    let ops = i18n::plural_operands_from_i64(2)
    assert(match prov.select_plural(locale, provider::Cardinal, ops) { Ok(_) => true, Err(_) => false })
    let mut dopts = provider::default_date_options()
    dopts.date_style = provider::DateStyleMedium
    dopts.time_style = provider::TimeStyleLong
    dopts.time_zone_name = provider::TzNameNone
    assert(match native::format_instant(prov, mut p, locale, inst, zone, dopts) { Ok(r) => r.text.len > 0, Err(_) => false })
    assert(match native::to_uppercase_locale(prov, mut p, locale, "istanbul") { Ok(s) => s.len > 0, Err(_) => false })
    assert(match prov.compare_strings(locale, "a", "b", provider::default_collation_options()) { Ok(slice::Less) => true, _ => false })

    // 2. Fallback case: zone without localized display name (Asia/Kathmandu) falls back deterministically to explicit numeric offset (+5:45 / +٥:٤٥).
    let fb = match native::format_instant(prov, mut p, locale, inst, "Asia/Kathmandu", dopts) {
        Ok(r) => r,
        Err(_) => {
            assert(false)
            return
        },
    }
    assert(fb.resolved.offset_secs == 20700)
    assert(fb.text.len > 0)

    // 3. Unsupported operation cases (fail closed):
    //    - Non-Gregorian calendar
    let mut bad_cal = dopts
    bad_cal.calendar = "islamic"
    assert(match native::format_instant(prov, mut p, locale, inst, zone, bad_cal) {
        Err(provider::UnsupportedFeature) => true,
        _ => false,
    })
    //    - Unsupported CurrencyName display
    let mut bad_cur = i18n::default_currency_options()
    bad_cur.display = provider::CurrencyName
    assert(match prov.format_currency(mut p, locale, money, bad_cur) {
        Err(provider::UnsupportedFeature) => true,
        _ => false,
    })
    //    - Unsupported -u-co- tailoring
    let mut bad_co = provider::default_collation_options()
    bad_co.collation_type = "phonebk"
    assert(match prov.compare_strings(locale, "a", "b", bad_co) {
        Err(provider::UnsupportedFeature) => true,
        _ => false,
    })
    //    - Unknown time zone
    assert(match native::format_instant(prov, mut p, locale, inst, "Mars/Olympus", dopts) {
        Err(provider::InvalidTimeZone) => true,
        _ => false,
    })
}

@test
fn all_six_approved_locales_have_positive_fallback_and_unsupported_coverage() {
    let prov = match load_full() {
        Ok(p) => p,
        Err(_) => {
            assert(false)
            return
        },
    }
    check_locale_matrix(prov, "en-US", "USD", "America/New_York")
    check_locale_matrix(prov, "fr-FR", "EUR", "Europe/Paris")
    check_locale_matrix(prov, "tr-TR", "TRY", "Europe/Istanbul")
    check_locale_matrix(prov, "ar-EG", "EGP", "Africa/Cairo")
    check_locale_matrix(prov, "pl-PL", "PLN", "Europe/Warsaw")
    check_locale_matrix(prov, "ja-JP", "JPY", "Asia/Tokyo")

    // Unsupported locale fails closed even under conflicting LC_ALL.
    assert(match prov.compare_strings("de-DE", "a", "b", provider::default_collation_options()) {
        Err(provider::UnsupportedLocale) => true,
        _ => false,
    })
}

@test
fn date_pattern_cache_enforces_strict_upper_bound_and_prevents_unbounded_growth() {
    // Reject capacity 0 and capacity > 8 deterministically.
    assert(match native::date_pattern_cache(0) {
        Err(provider::InvalidInput) => true,
        _ => false,
    })
    assert(match native::date_pattern_cache(9) {
        Err(provider::InvalidInput) => true,
        _ => false,
    })
    let prov = match load_full() {
        Ok(p) => p,
        Err(_) => {
            assert(false)
            return
        },
    }
    let mut cache = match native::date_pattern_cache(8) {
        Ok(c) => c,
        Err(_) => {
            assert(false)
            return
        },
    }
    let inst = time::SystemTime { secs: 1772955005, nanos: 0 }
    // Issue 24 distinct (locale, date_style) combinations (6 locales * 4 styles).
    for li in 0..6 {
        let loc = if li == 0 {
            "en-US"
        } else if li == 1 {
            "fr-FR"
        } else if li == 2 {
            "tr-TR"
        } else if li == 3 {
            "ar-EG"
        } else if li == 4 {
            "pl-PL"
        } else {
            "ja-JP"
        }
        for si in 0..4 {
            let mut dopts = provider::default_date_options()
            dopts.date_style = if si == 0 {
                provider::DateStyleFull
            } else if si == 1 {
                provider::DateStyleLong
            } else if si == 2 {
                provider::DateStyleMedium
            } else {
                provider::DateStyleShort
            }
            dopts.time_style = provider::TimeStyleNone
            dopts.time_zone_name = provider::TzNameNone
            pool p = StackPool::fixed(4096)
            assert(match native::format_instant_cached(prov, mut cache, mut p, loc, inst, "UTC", dopts) {
                Ok(r) => r.text.len > 0,
                Err(_) => false,
            })
            assert(cache.len <= 8)
        }
    }
    assert(cache.len == 8)
    assert(cache.misses == 24)
    assert(cache.evictions == 16)
}
"#;
    fs::write(&driver, src).expect("write 6-locale matrix driver");

    let bin = env!("CARGO_BIN_EXE_trout");
    let out = Command::new(bin)
        .args(["test", "--backend", "cranelift"])
        .arg(&driver)
        .env("LC_ALL", "de_DE.UTF-8")
        .env("TZ", "Pacific/Auckland")
        .output()
        .expect("run 6-locale matrix test");
    assert!(
        out.status.success(),
        "6-locale matrix test failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn offline_data_refresh_sort_key_invalidation_rollback_and_schema_rejection() {
    let root = repo_root();
    let scratch = NativeScratch::create().expect("scratch");

    // 1. Offline refresh: mutate fr-FR group_sep U+202F -> ASCII space & bump CLDR version -> 48.1-sim.
    let cldr_src =
        fs::read_to_string(root.join("data/i18n/cldr-48-subset.json")).expect("read cldr src");
    let mut_src_path = scratch.join("cldr-48.1-sim.json");
    let refreshed_bundle_path = scratch.join("cldr-48.1-sim.trld");
    let rollback_bundle_path = scratch.join("cldr-48.0-rollback.trld");
    let prep = Command::new("python3")
        .arg("-c")
        .arg(
            r#"
import json, sys
d = json.loads(open(sys.argv[1], encoding="utf-8").read())
d["cldr_version"] = "48.1-sim"
d["locales"]["fr-FR"]["group_sep"] = " "
open(sys.argv[2], "w", encoding="utf-8", newline="\n").write(json.dumps(d, indent=2, ensure_ascii=False) + "\n")
"#,
        )
        .arg(root.join("data/i18n/cldr-48-subset.json"))
        .arg(&mut_src_path)
        .output()
        .expect("prepare mutated CLDR source");
    assert!(prep.status.success());

    let gen_ref = Command::new("python3")
        .arg(root.join("ci/generate-cldr-data.py"))
        .args(["--input"])
        .arg(&mut_src_path)
        .args(["--emit-bundle"])
        .arg(&refreshed_bundle_path)
        .output()
        .expect("generate refreshed CLDR bundle");
    assert!(
        gen_ref.status.success(),
        "refreshed bundle gen failed: {}",
        String::from_utf8_lossy(&gen_ref.stderr)
    );
    let gen_rb = Command::new("python3")
        .arg(root.join("ci/generate-cldr-data.py"))
        .args(["--emit-bundle"])
        .arg(&rollback_bundle_path)
        .output()
        .expect("generate rollback CLDR bundle");
    assert!(gen_rb.status.success());

    let refreshed_raw = fs::read_to_string(&refreshed_bundle_path).expect("read refreshed");
    let rollback_raw = fs::read_to_string(&rollback_bundle_path).expect("read rollback");
    assert_ne!(refreshed_raw, rollback_raw);
    assert!(cldr_src.contains("48.0"));

    // 2. Run a Trout program proving:
    //    - Changed spacing (U+202F -> ASCII space) is caught immediately.
    //    - Sort keys across CLDR 48.0 vs 48.1-sim fail closed with IncompatibleContractVersion.
    //    - Rollback bundle reproduces exact checked-in default_bundle_raw() byte-for-byte.
    //    - Unsupported schema versions (TRLD1 v2 / TRTZ1 v2) and truncated data fail closed.
    let ref_esc = escape_trout_str(&refreshed_raw);
    let rb_esc = escape_trout_str(&rollback_raw);
    let driver = scratch.join("test_refresh_rollback.tr");
    let src = format!(
        r#"
use std::i18n
use std::i18n::collation
use std::i18n::native
use std::i18n::native_data
use std::i18n::provider
use std::i18n::tz

@test
fn refresh_invalidates_sort_keys_catches_spacing_drift_and_rolls_back_identically() {{
    let b48 = match native::load_bundle(native_data::default_bundle_raw(), i18n::current_contract_version()) {{
        Ok(b) => b,
        Err(_) => {{ assert(false); return }},
    }}
    let b481 = match native::load_bundle("{ref_esc}", i18n::current_contract_version()) {{
        Ok(b) => b,
        Err(_) => {{ assert(false); return }},
    }}
    // Rollback bundle matches checked-in 48.0 payload byte-for-byte!
    assert("{rb_esc}" == native_data::default_bundle_raw())

    let p48 = match native::native_provider(b48) {{ Ok(p) => p, Err(_) => {{ assert(false); return }} }}
    let p481 = match native::native_provider(b481) {{ Ok(p) => p, Err(_) => {{ assert(false); return }} }}

    pool p = StackPool::fixed(8192)
    let amt = match i18n::parse_decimal("1234.50") {{ Ok(v) => v, Err(_) => {{ assert(false); return }} }}
    let eur = match i18n::currency_amount(amt, "EUR") {{ Ok(v) => v, Err(_) => {{ assert(false); return }} }}
    let f48 = match p48.format_currency(mut p, "fr-FR", eur, i18n::default_currency_options()) {{ Ok(s) => s, Err(_) => "" }}
    let f481 = match p481.format_currency(mut p, "fr-FR", eur, i18n::default_currency_options()) {{ Ok(s) => s, Err(_) => "" }}
    // Exact byte check catches U+202F -> ASCII space mutation immediately!
    assert_eq(f48, "1\u{{202f}}234,50\u{{00a0}}€")
    assert_eq(f481, "1 234,50\u{{00a0}}€")
    assert(f48 != f481)

    // Sort keys built under CLDR 48.0 vs 48.1-sim are rejected deterministically (cache invalidation)!
    let opts = provider::default_collation_options()
    let k48 = match native::build_sort_key(p48, mut p, "fr-FR", "côte", opts) {{ Ok(k) => k, Err(_) => {{ assert(false); return }} }}
    let k481 = match native::build_sort_key(p481, mut p, "fr-FR", "côte", opts) {{ Ok(k) => k, Err(_) => {{ assert(false); return }} }}
    assert(match collation::compare_sort_keys(k48, k481) {{
        Err(provider::IncompatibleContractVersion) => true,
        _ => false,
    }})

    // Unsupported schema major versions & truncated bundles fail closed!
    assert(match native::load_bundle("TRLD1|2|0|222|48.0|17.0.0|0|0|0|0000000000000000\n", i18n::current_contract_version()) {{
        Err(provider::IncompatibleContractVersion) => true,
        _ => false,
    }})
    assert(match native::load_bundle("TRLD1|1|0|222|48.0|17.0.0|6|9|9999|0000000000000000\nC|USD|2\n", i18n::current_contract_version()) {{
        Err(provider::MissingData) => true,
        _ => false,
    }})
    assert(match tz::load_bundle("TRTZ1|2|0|2026e|-2208988800|4133980799|0|0|0|0|0000000000000000\n") {{
        Err(tz::TzIncompatibleSchema) => true,
        _ => false,
    }})
}}
"#
    );
    fs::write(&driver, src).expect("write refresh rollback driver");

    let bin = env!("CARGO_BIN_EXE_trout");
    let out = Command::new(bin)
        .args(["test", "--backend", "cranelift"])
        .arg(&driver)
        .output()
        .expect("run refresh/rollback test");
    assert!(
        out.status.success(),
        "refresh/rollback test failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn showcase_example_and_offline_native_ci_gate_pass_across_targets() {
    let root = repo_root();
    let bin = env!("CARGO_BIN_EXE_trout");
    let showcase = root.join("examples/runnable/i18n_native_showcase.tr");

    // 1. Run showcase on both Cranelift and LLVM --release under hostile host LC_ALL/TZ.
    let mut outputs = Vec::new();
    for args in [
        vec!["run", "--backend", "cranelift"],
        vec!["run", "--release"],
    ] {
        let out = Command::new(bin)
            .args(&args)
            .arg(&showcase)
            .env("LC_ALL", "de_DE.UTF-8")
            .env("LANG", "tr_TR.UTF-8")
            .env("TZ", "Pacific/Auckland")
            .output()
            .expect("run showcase");
        assert!(
            out.status.success(),
            "showcase {args:?} failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        outputs.push(String::from_utf8(out.stdout).expect("utf8"));
    }
    assert_eq!(outputs[0], outputs[1], "Cranelift vs LLVM release mismatch");

    // 2. Execute the offline native qualification CI gate end-to-end.
    let gate = Command::new("python3")
        .arg(root.join("ci/check_i18n_native_qualification.py"))
        .env("TROUT_BIN", bin)
        .output()
        .expect("run check_i18n_native_qualification.py");
    assert!(
        gate.status.success(),
        "check_i18n_native_qualification.py failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&gate.stdout),
        String::from_utf8_lossy(&gate.stderr)
    );
}
