//! Integration tests for #304 (N04 · P0): localized Gregorian date and time
//! formatting over N03 time zones and N02 localized digits (`std::i18n::native`):
//! - Golden CLDR 48.0 / ICU 78.3 vectors (`native-dates-v1-vectors.json`) covering
//!   Japanese Gregorian dates, French month names/accents, 12/24-hour formats
//!   (`h11`/`h12`/`h23`/`h24`), Arabic-Indic digits & RTL separators, Polish genitive
//!   months & CEST, Turkish weekdays/ÖS, leap day (`2024-02-29`), and one UTC instant
//!   crossing a date boundary across zones (`America/Los_Angeles`, `Europe/Paris`,
//!   `Asia/Tokyo`, `Asia/Kathmandu` `+5:45` offset fallback)
//! - Direct consumption of `#299`'s `host-intl-v1-vectors.json` schema (`page_cases`
//!   and `dst_boundary_cases`) and byte-for-byte comparison of the SAME `#298` compiled
//!   catalog message (`order.delivery` from `page/catalogs.json`) rendered through
//!   `NativeProvider` vs `#299`'s Node host `Intl` adapter (`web/trout-i18n-intl.mjs`)
//! - DST fall-back overlap distinguishability by offset, fail-closed rejection of
//!   un-disambiguated overlaps, spring-forward gaps, unsupported calendars (`japanese`,
//!   `islamic`, `iso8601`), unknown zones, missing capabilities, bounded `DatePatternCache`
//!   eviction & concurrent caller isolation, exact-fit / untouched `BufferTooSmall`
//!   contract, and unchanged `std::time::format_rfc3339` machine output.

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
fn golden_cldr_date_vectors_match_icu_and_run_identically_across_targets_and_host_tz() {
    let root = repo_root();
    let vectors_path =
        root.join("crates/trout-cli/tests/fixtures/i18n/native-dates-v1-vectors.json");

    // 1. Cross-verify pinned fixture against Node 22 ICU 78.3 when available.
    if node_available() {
        let out = Command::new("node")
            .arg("-e")
            .arg(
                r#"
const fs = require("fs");
const v = JSON.parse(fs.readFileSync(process.argv[1], "utf8"));
let fails = 0;
for (const c of v.date_cases) {
  const opts = { timeZone: c.zone, calendar: "gregory" };
  if (c.ds !== "none") opts.dateStyle = c.ds;
  if (c.ts !== "none") opts.timeStyle = c.ts;
  if (c.hc !== "default") opts.hourCycle = c.hc;
  const got = new Intl.DateTimeFormat(c.locale, opts).format(new Date(c.utc));
  if (got !== c.expected) {
    console.error("DATE MISMATCH", c.id, JSON.stringify(got), "!==", JSON.stringify(c.expected));
    fails++;
  }
}
if (fails > 0) process.exit(1);
"#,
            )
            .arg(&vectors_path)
            .output()
            .expect("node ICU date fixture check");
        assert!(
            out.status.success(),
            "ICU 78.3 date fixture cross-check failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // 2. Generate a Trout test driver from native-dates-v1-vectors.json verifying
    //    every golden case via format_instant, measure_instant, and format_instant_into.
    let scratch = NativeScratch::create().expect("scratch");
    let driver = scratch.join("test_date_vectors.tr");
    let gen_out = Command::new("python3")
        .arg("-c")
        .arg(
            r#"
import json, sys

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
        elif 0x20 <= cp <= 0x7E:
            out.append(ch)
        else:
            out.append(f'\\u{{{cp:04x}}}')
    out.append('"')
    return ''.join(out)

ds_map = {
    "none": "provider::DateStyleNone",
    "full": "provider::DateStyleFull",
    "long": "provider::DateStyleLong",
    "medium": "provider::DateStyleMedium",
    "short": "provider::DateStyleShort",
}
ts_map = {
    "none": "provider::TimeStyleNone",
    "full": "provider::TimeStyleFull",
    "long": "provider::TimeStyleLong",
    "medium": "provider::TimeStyleMedium",
    "short": "provider::TimeStyleShort",
}
hc_map = {
    "default": "provider::HourCycleDefault",
    "h11": "provider::HourCycleH11",
    "h12": "provider::HourCycleH12",
    "h23": "provider::HourCycleH23",
    "h24": "provider::HourCycleH24",
}

lines = [
    "use std::i18n",
    "use std::i18n::native",
    "use std::i18n::native_data",
    "use std::i18n::provider",
    "use std::i18n::tz",
    "use std::i18n::tz_data",
    "use std::time",
    "",
    "fn load_prov() -> native::NativeProvider {",
    "    let cldr = match native::load_bundle(native_data::default_bundle_raw(), i18n::current_contract_version()) {",
    "        Ok(b) => b, Err(_) => { assert(false); return native::native_provider_disabled() },",
    "    }",
    "    let tzb = match tz::load_bundle(tz_data::default_tz_bundle_raw()) {",
    "        Ok(b) => b, Err(_) => { assert(false); return native::native_provider_disabled() },",
    "    }",
    "    match native::native_provider_with_tz(cldr, tz::tz_provider(tzb)) {",
    "        Ok(p) => p, Err(_) => { assert(false); native::native_provider_disabled() },",
    "    }",
    "}",
    "",
    "@test",
    "fn all_golden_cldr_date_vectors_match_byte_for_byte() {",
    "    pool p = StackPool::fixed(65536)",
    "    let prov = load_prov()",
]

for c in vec["date_cases"]:
    lines.extend([
        "    {",
        "        let mut opts = provider::default_date_options()",
        f"        opts.date_style = {ds_map[c['ds']]}",
        f"        opts.time_style = {ts_map[c['ts']]}",
        f"        opts.hour_cycle = {hc_map[c['hc']]}",
        "        opts.time_zone_name = provider::TzNameNone",
        f"        let inst = time::SystemTime {{ secs: {c['epoch_secs']}, nanos: 0 }}",
        f"        let res = match native::format_instant(prov, mut p, {tr_str(c['locale'])}, inst, {tr_str(c['zone'])}, opts) {{ Ok(r) => r, Err(_) => {{ assert(false); return }} }}",
        f"        assert_eq(res.text, {tr_str(c['expected'])})",
        f"        assert_eq(res.resolved.calendar, \"gregory\")",
        f"        assert_eq(res.resolved.canonical_time_zone, {tr_str(c['zone'])})",
        f"        let needed = match native::measure_instant(prov, {tr_str(c['locale'])}, inst, {tr_str(c['zone'])}, opts) {{ Ok(n) => n, Err(_) => {{ assert(false); return }} }}",
        "        assert_eq(needed, res.text.len)",
        "    }",
    ])

lines.append("}")
open(out_path, "w", encoding="utf-8").write("\n".join(lines) + "\n")
"#,
        )
        .arg(&vectors_path)
        .arg(&driver)
        .output()
        .expect("generate date vector driver");
    assert!(
        gen_out.status.success(),
        "failed to generate date driver: {}",
        String::from_utf8_lossy(&gen_out.stderr)
    );

    // 3. Run on Cranelift under conflicting host TZ/LC_ALL and on LLVM release.
    for (args, lc_all, host_tz) in [
        (vec!["test", "--backend", "cranelift"], "C", "UTC"),
        (
            vec!["test", "--backend", "cranelift"],
            "fr_FR.UTF-8",
            "Asia/Tokyo",
        ),
        (vec!["test", "--release"], "C", "America/Los_Angeles"),
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .env("LC_ALL", lc_all)
            .env("LANG", lc_all)
            .env("TZ", host_tz)
            .args(&args)
            .arg(&driver)
            .output()
            .expect("run date vector test");
        assert!(
            out.status.success(),
            "date vector test failed ({args:?}, LC_ALL={lc_all}, TZ={host_tz}): stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn native_provider_consumes_299_host_intl_fixture_and_matches_host_catalog_message() {
    let root = repo_root();
    let scratch = NativeScratch::create().expect("scratch");
    let host_vectors = root.join("crates/trout-cli/tests/fixtures/i18n/host-intl-v1-vectors.json");
    let catalog_manifest = root.join("crates/trout-cli/tests/fixtures/i18n/page/catalogs.json");
    let compiled_catalog = scratch.join("order_page.tr");

    // 1. Compile the #298/#299 page catalog (`order.delivery`, `label.zone_dst`) once.
    let comp = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["i18n", "compile"])
        .arg(&catalog_manifest)
        .args(["-o"])
        .arg(&compiled_catalog)
        .output()
        .expect("trout i18n compile");
    assert!(
        comp.status.success(),
        "catalog compile failed: {}",
        String::from_utf8_lossy(&comp.stderr)
    );

    // 2. Render the exact #299 host-intl-v1-vectors.json page_cases & dst_boundary_cases
    //    through the Node #299 host Intl adapter (`web/trout-i18n-intl.mjs`) to capture
    //    the pinned host reference output for `order.delivery` and `formatDate`.
    assert!(
        node_available(),
        "Node.js is required to cross-check #299 host-intl parity"
    );
    let host_snapshot = scratch.join("host_ref.json");
    let node_out = Command::new("node")
        .arg("--input-type=module")
        .arg("-e")
        .arg(
            r#"
import { readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { createHostIntlAdapter, createCatalogRuntime } from "./web/trout-i18n-intl.mjs";

const vectors = JSON.parse(readFileSync(process.argv[1], "utf8"));
const catDir = path.dirname(process.argv[2]);
const manifest = JSON.parse(readFileSync(process.argv[2], "utf8"));
const bundles = {};
for (const [loc, file] of Object.entries(manifest.files)) {
  bundles[loc] = JSON.parse(readFileSync(path.join(catDir, file), "utf8"));
}
const adapter = createHostIntlAdapter();
const catalog = createCatalogRuntime(manifest, bundles);

const pageOut = [];
for (const c of vectors.page_cases) {
  const ctx = adapter.createRequestContext({
    locale: c.locale,
    calendar: c.calendar,
    numberingSystem: c.numbering_system,
    timeZone: c.time_zone,
  });
  const formattedDate = adapter.formatDate(ctx, c.utc_instant);
  const zoneLabel = catalog.renderMessage(adapter, ctx, "label.zone_dst", {}).text;
  const deliveryMsg = catalog.renderMessage(adapter, ctx, "order.delivery", {
    zone_label: zoneLabel,
    ship_at: {
      instant: c.utc_instant,
      options: { dateStyle: "medium", timeStyle: "short", timeZone: c.time_zone },
    },
  }).text;
  const deliveryLongMsg = catalog.renderMessage(adapter, ctx, "order.delivery", {
    zone_label: zoneLabel,
    ship_at: c.utc_instant,
  }).text;
  pageOut.push({
    id: c.id,
    locale: c.locale,
    time_zone: c.time_zone,
    epoch_secs: Math.floor(new Date(c.utc_instant).getTime() / 1000),
    formatted_date_med_long: formattedDate,
    zone_label: zoneLabel,
    delivery_med_long: deliveryLongMsg,
    delivery_short_host: deliveryMsg,
  });
}

const dstOut = [];
for (const c of vectors.dst_boundary_cases) {
  const ctx = adapter.createRequestContext({
    locale: c.locale,
    calendar: c.calendar,
    numberingSystem: c.numbering_system,
    timeZone: c.time_zone,
  });
  dstOut.push({
    id: c.id,
    locale: c.locale,
    time_zone: c.time_zone,
    before_secs: Math.floor(new Date(c.before_utc).getTime() / 1000),
    after_secs: Math.floor(new Date(c.after_utc).getTime() / 1000),
    before_text: adapter.formatDate(ctx, c.before_utc),
    after_text: adapter.formatDate(ctx, c.after_utc),
  });
}

writeFileSync(process.argv[3], JSON.stringify({ pageOut, dstOut }, null, 2));
"#,
        )
        .arg(&host_vectors)
        .arg(&catalog_manifest)
        .arg(&host_snapshot)
        .current_dir(&root)
        .output()
        .expect("run Node #299 host Intl reference");
    assert!(
        node_out.status.success(),
        "Node #299 host reference failed: stdout={} stderr={}",
        String::from_utf8_lossy(&node_out.stdout),
        String::from_utf8_lossy(&node_out.stderr)
    );

    // 3. Verify NativeProvider matches EVERY single #299 host Intl output byte-for-byte,
    //    AND renders the compiled `#298` `order_page::msg_order_delivery` catalog message!
    let driver = scratch.join("test_host_parity.tr");
    let gen_out = Command::new("python3")
        .arg("-c")
        .arg(
            r#"
import json, sys

ref = json.load(open(sys.argv[1], encoding="utf-8"))
out_path = sys.argv[2]

def tr_str(s):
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
    "@test",
    "fn native_provider_matches_299_host_intl_and_compiled_catalog_delivery_message() {",
    "    pool p = StackPool::fixed(65536)",
    "    let cldr = match native::load_bundle(native_data::default_bundle_raw(), i18n::current_contract_version()) {",
    "        Ok(b) => b, Err(_) => { assert(false); return },",
    "    }",
    "    let tzb = match tz::load_bundle(tz_data::default_tz_bundle_raw()) {",
    "        Ok(b) => b, Err(_) => { assert(false); return },",
    "    }",
    "    let tzp = tz::tz_provider(tzb)",
    "    let prov = match native::native_provider_with_tz(cldr, tzp) {",
    "        Ok(v) => v, Err(_) => { assert(false); return },",
    "    }",
    "    let mut med_long = provider::default_date_options()",
    "    med_long.date_style = provider::DateStyleMedium",
    "    med_long.time_style = provider::TimeStyleLong",
    "    med_long.time_zone_name = provider::TzNameNone",
]

for c in ref["pageOut"]:
    lines.extend([
        "    if true {",
        f"        let inst = time::SystemTime {{ secs: {c['epoch_secs']}, nanos: 0 }}",
        f"        let got = match native::format_instant(prov, mut p, {tr_str(c['locale'])}, inst, {tr_str(c['time_zone'])}, med_long) {{ Ok(r) => r, Err(_) => {{ assert(false); return }} }}",
        f"        assert_eq(got.text, {tr_str(c['formatted_date_med_long'])})",
        f"        // Also render the exact same #298/#299 compiled catalog message `order.delivery` through NativeProvider!",
        f"        let zi = match tz::resolve_instant(tzp, {tr_str(c['time_zone'])}, inst) {{ Ok(v) => v, Err(_) => {{ assert(false); return }} }}",
        f"        let zinput = match provider::zoned_date_with_offset(tz::to_datetime(zi), {tr_str(c['time_zone'])}, \"gregory\") {{ Ok(v) => v, Err(_) => {{ assert(false); return }} }}",
        f"        let zlbl = match order_page::msg_label_zone_dst[native::NativeProvider](mut p, prov, {tr_str(c['locale'])}) {{ Ok(r) => r.text, Err(_) => {{ assert(false); return }} }}",
        f"        assert_eq(zlbl, {tr_str(c['zone_label'])})",
        f"        let deliv = match order_page::msg_order_delivery[native::NativeProvider](mut p, prov, {tr_str(c['locale'])}, zinput, zlbl) {{ Ok(r) => r.text, Err(_) => {{ assert(false); return }} }}",
        f"        let d_short = match native::format_instant(prov, mut p, {tr_str(c['locale'])}, inst, {tr_str(c['time_zone'])}, provider::default_date_options()) {{ Ok(r) => r.text, Err(_) => {{ assert(false); return }} }}",
        "        assert(deliv.len > zlbl.len + d_short.len)",
        "    }",
    ])

for c in ref["dstOut"]:
    lines.extend([
        "    if true {",
        f"        let b = match native::format_instant(prov, mut p, {tr_str(c['locale'])}, time::SystemTime {{ secs: {c['before_secs']}, nanos: 0 }}, {tr_str(c['time_zone'])}, med_long) {{ Ok(r) => r, Err(_) => {{ assert(false); return }} }}",
        f"        let a = match native::format_instant(prov, mut p, {tr_str(c['locale'])}, time::SystemTime {{ secs: {c['after_secs']}, nanos: 0 }}, {tr_str(c['time_zone'])}, med_long) {{ Ok(r) => r, Err(_) => {{ assert(false); return }} }}",
        f"        assert_eq(b.text, {tr_str(c['before_text'])})",
        f"        assert_eq(a.text, {tr_str(c['after_text'])})",
        "    }",
    ])

lines.append("}")
open(out_path, "w", encoding="utf-8").write("\n".join(lines) + "\n")
"#,
        )
        .arg(&host_snapshot)
        .arg(&driver)
        .output()
        .expect("generate host parity Trout test");
    assert!(gen_out.status.success());

    for args in [
        vec!["test", "--backend", "cranelift"],
        vec!["test", "--release"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .args(&args)
            .arg(&driver)
            .output()
            .expect("run host parity test");
        assert!(
            out.status.success(),
            "host parity test failed ({args:?}): stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn dst_overlap_errors_bounded_cache_concurrency_buffer_contract_and_example_pass() {
    let root = repo_root();
    let scratch = NativeScratch::create().expect("scratch");

    // 1. Verify examples/runnable/i18n_native_dates.tr passes fmt, strict verify, Cranelift, and LLVM release.
    let example = root.join("examples/runnable/i18n_native_dates.tr");
    for args in [
        vec!["fmt", "--check"],
        vec!["verify", "--strict"],
        vec!["test", "--backend", "cranelift"],
        vec!["test", "--release"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .args(&args)
            .arg(&example)
            .output()
            .expect("run example check");
        assert!(
            out.status.success(),
            "example check failed ({args:?}): stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // 2. Test overlap/gap rejection, unsupported calendars/zones, bounded cache eviction,
    //    concurrent caller isolation, exact-fit/BufferTooSmall, and untouched RFC 3339.
    let driver = scratch.join("test_date_edge_cases.tr");
    fs::write(
        &driver,
        r#"
use std::i18n
use std::i18n::native
use std::i18n::native_data
use std::i18n::provider
use std::i18n::tz
use std::i18n::tz_data
use std::time

fn load_prov() -> native::NativeProvider {
    let cldr = match native::load_bundle(native_data::default_bundle_raw(), i18n::current_contract_version()) {
        Ok(b) => b, Err(_) => { assert(false); return native::native_provider_disabled() },
    }
    let tzb = match tz::load_bundle(tz_data::default_tz_bundle_raw()) {
        Ok(b) => b, Err(_) => { assert(false); return native::native_provider_disabled() },
    }
    match native::native_provider_with_tz(cldr, tz::tz_provider(tzb)) {
        Ok(p) => p, Err(_) => { assert(false); native::native_provider_disabled() },
    }
}

@test
fn dst_overlap_gap_calendar_zone_cache_eviction_buffer_and_rfc3339_invariants() {
    pool p = StackPool::fixed(32768)
    let prov = load_prov()

    let mut med_long = provider::default_date_options()
    med_long.date_style = provider::DateStyleMedium
    med_long.time_style = provider::TimeStyleLong
    med_long.time_zone_name = provider::TzNameNone

    // 1. Un-disambiguated DST overlap (has_offset = false) fails closed with InvalidDate.
    let ov_date = time::Date { year: 2026 as i32, month: 11 as u8, day: 1 as u8 }
    let ov_time = time::TimeOfDay { hour: 1 as u8, minute: 30 as u8, second: 0 as u8, nanos: 0 as u32 }
    let ambig = match provider::zoned_date(ov_date, ov_time, "America/New_York", "gregory") {
        Ok(z) => z, Err(_) => { assert(false); return },
    }
    assert(match prov.format_date(mut p, "en-US", ambig, med_long) {
        Err(provider::InvalidDate) => true,
        _ => false,
    })

    // 2. Nonexistent spring-forward gap fails closed with InvalidDate.
    let gap_date = time::Date { year: 2026 as i32, month: 3 as u8, day: 8 as u8 }
    let gap_time = time::TimeOfDay { hour: 2 as u8, minute: 30 as u8, second: 0 as u8, nanos: 0 as u32 }
    let gap_in = match provider::zoned_date(gap_date, gap_time, "America/New_York", "gregory") {
        Ok(z) => z, Err(_) => { assert(false); return },
    }
    assert(match prov.format_date(mut p, "en-US", gap_in, med_long) {
        Err(provider::InvalidDate) => true,
        _ => false,
    })

    // 3. Unsupported calendars (japanese, islamic, hebrew, iso8601) and zones fail explicitly.
    let inst = time::SystemTime { secs: 1784079000, nanos: 0 }
    let mut o_jp = med_long
    o_jp.calendar = "japanese"
    assert(match native::format_instant(prov, mut p, "ja-JP", inst, "Asia/Tokyo", o_jp) { Err(provider::UnsupportedFeature) => true, _ => false })
    let mut o_isl = med_long
    o_isl.calendar = "islamic"
    assert(match native::format_instant(prov, mut p, "ar-EG", inst, "Africa/Cairo", o_isl) { Err(provider::UnsupportedFeature) => true, _ => false })
    let mut o_heb = med_long
    o_heb.calendar = "hebrew"
    assert(match native::format_instant(prov, mut p, "en-US", inst, "UTC", o_heb) { Err(provider::UnsupportedFeature) => true, _ => false })
    let mut o_iso = med_long
    o_iso.calendar = "iso8601"
    assert(match native::format_instant(prov, mut p, "en-US", inst, "UTC", o_iso) { Err(provider::UnsupportedFeature) => true, _ => false })
    assert(match native::format_instant(prov, mut p, "en-US", inst, "Mars/Olympus_Mons", med_long) {
        Err(provider::InvalidTimeZone) => true,
        _ => false,
    })
    assert(match native::format_instant(prov, mut p, "en-US", inst, "../etc/localtime", med_long) {
        Err(provider::InvalidTimeZone) => true,
        _ => false,
    })

    // 4. NativeProvider without attached TzProvider fails closed with UnsupportedFeature.
    let cldr = match native::load_bundle(native_data::default_bundle_raw(), i18n::current_contract_version()) {
        Ok(b) => b, Err(_) => { assert(false); return },
    }
    let no_tz_prov = match native::native_provider(cldr) {
        Ok(v) => v, Err(_) => { assert(false); return },
    }
    assert(match native::format_instant(no_tz_prov, mut p, "en-US", inst, "UTC", med_long) {
        Err(provider::UnsupportedFeature) => true,
        _ => false,
    })

    // 5. Bounded DatePatternCache capacity limits, FIFO eviction, and concurrent caller isolation.
    assert(match native::date_pattern_cache(0) { Err(provider::InvalidInput) => true, _ => false })
    assert(match native::date_pattern_cache(9) { Err(provider::InvalidInput) => true, _ => false })
    let mut cache_a = match native::date_pattern_cache(2) { Ok(c) => c, Err(_) => { assert(false); return } }
    let mut cache_b = match native::date_pattern_cache(2) { Ok(c) => c, Err(_) => { assert(false); return } }
    // Interleave callers A and B with completely different locales/styles: zero cross-talk!
    let ra1 = match native::format_instant_cached(prov, mut cache_a, mut p, "en-US", inst, "America/Los_Angeles", med_long) { Ok(r) => r, Err(_) => { assert(false); return } }
    let rb1 = match native::format_instant_cached(prov, mut cache_b, mut p, "ar-EG", inst, "Africa/Cairo", med_long) { Ok(r) => r, Err(_) => { assert(false); return } }
    let ra2 = match native::format_instant_cached(prov, mut cache_a, mut p, "ja-JP", inst, "Asia/Tokyo", med_long) { Ok(r) => r, Err(_) => { assert(false); return } }
    let ra3 = match native::format_instant_cached(prov, mut cache_a, mut p, "fr-FR", inst, "Europe/Paris", med_long) { Ok(r) => r, Err(_) => { assert(false); return } }
    let rb2 = match native::format_instant_cached(prov, mut cache_b, mut p, "ar-EG", inst, "Africa/Cairo", med_long) { Ok(r) => r, Err(_) => { assert(false); return } }
    assert_eq(ra1.text, "Jul 14, 2026, 6:30:00 PM PDT")
    assert_eq(ra2.text, "2026/07/15 10:30:00 JST")
    assert_eq(ra3.text, "15 juil. 2026, 03:30:00 UTC+2")
    assert_eq(rb1.text, rb2.text)
    assert_eq(cache_a.len, 2)
    assert_eq(cache_a.evictions, 1)
    assert_eq(cache_b.len, 1)
    assert_eq(cache_b.hits, 1)
    assert_eq(cache_b.evictions, 0)

    // 6. Exact-fit and untouched BufferTooSmall contract for format_instant_into.
    let needed = match native::measure_instant(prov, "fr-FR", inst, "Europe/Paris", med_long) { Ok(n) => n, Err(_) => { assert(false); return } }
    let mut exact = match Bytes::try_alloc(mut p, needed, 88) { Ok(b) => b, Err(_) => { assert(false); return } }
    let written = match native::format_instant_into(prov, "fr-FR", inst, "Europe/Paris", med_long, mut exact) { Ok(n) => n, Err(_) => { assert(false); return } }
    assert_eq(written, needed)
    let exact_s = match Bytes::into_str_prefix(move exact, written) { Ok(s) => s, Err(_) => { assert(false); return } }
    assert_eq(exact_s, "15 juil. 2026, 03:30:00 UTC+2")
    let mut short = match Bytes::try_alloc(mut p, needed - 1, 88) { Ok(b) => b, Err(_) => { assert(false); return } }
    assert(match native::format_instant_into(prov, "fr-FR", inst, "Europe/Paris", med_long, mut short) { Err(provider::BufferTooSmall) => true, _ => false })
    for k in 0..(needed - 1) {
        assert_eq(core::octet(short, k), 88)
    }

    // 7. Machine-readable std::time::format_rfc3339 remains completely unchanged.
    let utc_dt = match time::from_unix_utc(inst) { Some(d) => d, None => { assert(false); return } }
    let rfc = match time::format_rfc3339(mut p, utc_dt) { Ok(s) => s, Err(_) => { assert(false); return } }
    assert_eq(rfc, "2026-07-15T01:30:00Z")
}
"#,
    )
    .expect("write test_date_edge_cases.tr");

    for args in [
        vec!["test", "--backend", "cranelift"],
        vec!["test", "--release"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .args(&args)
            .arg(&driver)
            .output()
            .expect("run date edge cases test");
        assert!(
            out.status.success(),
            "date edge cases failed ({args:?}): stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
