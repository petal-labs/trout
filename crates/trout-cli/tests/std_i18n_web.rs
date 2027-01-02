//! End-to-end integration tests for host ECMA-402 `Intl` SSR and browser
//! hydration (`std::i18n::web` + `web/trout-i18n-intl.mjs` + `examples/wasm/i18n/`, #299):
//! - Pure-Trout `std/i18n/web.tr` and `examples/wasm/i18n/page_i18n.tr` verification on
//!   Cranelift, LLVM release, and freestanding `wasm32-unknown-unknown`
//! - Pinned server/browser SSR + hydration parity across English, French, Japanese,
//!   Arabic, and Polish (`text`, `lang`, `dir`, `calendar`, `numbering_system`, `time_zone`)
//! - French currency spacing (U+202F + U+00A0), DST-boundary times (spring-forward and
//!   fall-back overlap), missing locale data / unsupported option rejection without silent
//!   host-default fallback, large integers (> 2^53) preserved across the Wasm i64 bridge,
//!   translated placeholders + HTML/script boundary escaping, concurrent requests with
//!   bounded LRU formatter caching, intentional host-data/version/capability mismatch
//!   preserving SSR text, and zero initialization on unrelated pages.

#[allow(dead_code)]
mod wasm_support;

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};
use trout_llvm::NativeScratch;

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

fn node_available() -> bool {
    Command::new("node")
        .arg("-v")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[test]
fn std_i18n_web_and_compiled_page_catalog_pass_native_and_strict_verify() {
    let root = repo_root();
    let web_tr = root.join("std/i18n/web.tr");
    let wasm_tr = root.join("examples/wasm/i18n/page_i18n.tr");
    let page_manifest = root.join("crates/trout-cli/tests/fixtures/i18n/page/catalogs.json");

    for file in [&web_tr, &wasm_tr] {
        let fmt_out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .args(["fmt", "--check"])
            .arg(file)
            .output()
            .expect("trout fmt --check");
        assert!(
            fmt_out.status.success(),
            "fmt check failed for {}: {}",
            file.display(),
            String::from_utf8_lossy(&fmt_out.stderr)
        );

        let verify_out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .args(["verify", "--strict"])
            .arg(file)
            .output()
            .expect("trout verify --strict");
        assert!(
            verify_out.status.success(),
            "verify failed for {}: {}",
            file.display(),
            String::from_utf8_lossy(&verify_out.stderr)
        );

        for args in [
            vec!["test", "--backend", "cranelift"],
            vec!["test", "--release"],
        ] {
            let out = Command::new(env!("CARGO_BIN_EXE_trout"))
                .args(&args)
                .arg(file)
                .output()
                .expect("trout test");
            assert!(
                out.status.success(),
                "test {:?} failed for {}: stdout={} stderr={}",
                args,
                file.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    // Compile the shared page catalog using I04 `trout i18n compile` and run it
    // together with `std::i18n::web::render_page_html` on Cranelift & LLVM release.
    let scratch = NativeScratch::create().expect("scratch");
    let gen_catalog = scratch.join("order_page_catalog.tr");
    let compile_out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["i18n", "compile"])
        .arg(&page_manifest)
        .arg("-o")
        .arg(&gen_catalog)
        .output()
        .expect("trout i18n compile");
    assert!(
        compile_out.status.success(),
        "compile failed: {}",
        String::from_utf8_lossy(&compile_out.stderr)
    );

    let driver = scratch.join("main.tr");
    fs::write(
        &driver,
        r#"
use order_page_catalog
use std::i18n::lookup
use std::i18n::provider
use std::i18n::stub
use std::i18n::web
use std::time

fn main() -> i64 ! IO {
    pool p = StackPool::fixed(16384)
    let prov = stub::stub_provider()
    let region = match order_page_catalog::msg_label_region(mut p, prov, "ar-EG") {
        Ok(r) => r.text,
        Err(_) => return 1,
    }
    let zone = match order_page_catalog::msg_label_zone_dst(mut p, prov, "ar-EG") {
        Ok(r) => r.text,
        Err(_) => return 2,
    }
    let title = match order_page_catalog::msg_page_title(mut p, prov, "ar-EG", "Ada & <Grace>", region) {
        Ok(r) => r.text,
        Err(_) => return 3,
    }
    let total_dec = match provider::parse_decimal("1234.50") {
        Ok(d) => d,
        Err(_) => return 4,
    }
    let total_cur = match provider::currency_amount(total_dec, "EGP") {
        Ok(c) => c,
        Err(_) => return 5,
    }
    let count_dec = match provider::parse_decimal("5") {
        Ok(d) => d,
        Err(_) => return 11,
    }
    let summary = match order_page_catalog::msg_order_summary(mut p, prov, "ar-EG", count_dec, total_cur) {
        Ok(r) => r.text,
        Err(_) => return 6,
    }
    let d = time::Date { year: 2026, month: 6, day: 15 }
    let tod = time::TimeOfDay { hour: 10, minute: 0, second: 0, nanos: 0 }
    let zd = match provider::zoned_date(d, tod, "Africa/Cairo", "gregory") {
        Ok(z) => z,
        Err(_) => return 7,
    }
    let delivery = match order_page_catalog::msg_order_delivery(mut p, prov, "ar-EG", zd, zone) {
        Ok(r) => r.text,
        Err(_) => return 8,
    }
    let ref_msg = match order_page_catalog::msg_order_reference(mut p, prov, "ar-EG", 9007199254740993) {
        Ok(r) => r.text,
        Err(_) => return 9,
    }
    let caps = provider::ProviderCapabilities {
        contract: provider::current_contract_version(),
        kind: provider::StubProviderKind,
        flags: web::CAP_HOST_INTL_WEB,
        data_version: "stub-1.0",
    }
    let state = web::HydrationState {
        contract: provider::current_contract_version(),
        catalog_id: "order_page",
        locale: "ar-EG",
        direction: lookup::DirRtl,
        calendar: "gregory",
        numbering_system: "arab",
        time_zone: "Africa/Cairo",
        capabilities: caps,
        host_data_fingerprint: "fp-stub-ar",
        preserve_ssr_on_mismatch: true,
    }
    let slots = web::HydrationSlots {
        title: title,
        plural: summary,
        currency: "1234.50 EGP",
        date: delivery,
        reference: ref_msg,
    }
    let html = match web::render_page_html(mut p, state, slots) {
        Ok(h) => h,
        Err(_) => return 10,
    }
    println(html)
    0
}
"#,
    )
    .expect("write driver");

    for flags in [
        vec!["run", "--backend", "cranelift"],
        vec!["run", "--release"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .args(&flags)
            .arg(&driver)
            .output()
            .expect("run compiled page driver");
        assert!(
            out.status.success(),
            "flags={flags:?} stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let html = String::from_utf8_lossy(&out.stdout);
        assert!(
            html.contains("<html lang=\"ar-EG\" dir=\"rtl\">"),
            "html={html}"
        );
        assert!(html.contains("Ada &amp; &lt;Grace&gt;"), "html={html}");
        assert!(
            html.contains("9,007,199,254,740,993") || html.contains("9007199254740993"),
            "html={html}"
        );
        assert!(
            html.contains("\"time_zone\":\"Africa/Cairo\""),
            "html={html}"
        );
        assert!(
            html.contains("\"numbering_system\":\"arab\""),
            "html={html}"
        );
    }
}

#[test]
fn host_intl_ssr_hydration_pinned_pair_and_all_edge_cases() {
    if !node_available() || !wasm_support::has_wasm_clang() {
        return;
    }

    let root = repo_root();
    let scratch = NativeScratch::create().expect("scratch");
    let wasm_path = scratch.join("page_i18n.wasm");
    let wasm_src = root.join("examples/wasm/i18n/page_i18n.tr");

    let build_out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["build", "--bin", "--target", "wasm32-unknown-unknown", "-o"])
        .arg(&wasm_path)
        .arg(&wasm_src)
        .output()
        .expect("build freestanding wasm");
    assert!(
        build_out.status.success(),
        "wasm build failed: {}",
        String::from_utf8_lossy(&build_out.stderr)
    );

    // 1. Run the shipped executable example script both with and without Wasm.
    for with_wasm in [true, false] {
        let mut cmd = Command::new("node");
        cmd.arg(root.join("examples/wasm/i18n/ssr_hydrate.mjs"));
        if with_wasm {
            cmd.arg(&wasm_path);
        }
        let ex_out = cmd.output().expect("run ssr_hydrate.mjs");
        assert!(
            ex_out.status.success(),
            "ssr_hydrate.mjs (with_wasm={with_wasm}) failed: stdout={} stderr={}",
            String::from_utf8_lossy(&ex_out.stdout),
            String::from_utf8_lossy(&ex_out.stderr)
        );
    }

    // 2. Run the comprehensive verification harness covering every #299 acceptance criterion.
    let harness_path = scratch.join("verify_299.mjs");
    let adapter_url = file_url(&root.join("web/trout-i18n-intl.mjs"));
    let vectors_path = root.join("crates/trout-cli/tests/fixtures/i18n/host-intl-v1-vectors.json");
    let catalog_dir = root.join("crates/trout-cli/tests/fixtures/i18n/page");

    let harness = format!(
        r#"
import assert from "node:assert/strict";
import {{ readFile }} from "node:fs/promises";
import path from "node:path";
import {{
  CAP_CURRENCY,
  COMPAT_CAPABILITY_MISMATCH,
  COMPAT_CONTRACT_MISMATCH,
  COMPAT_DATA_MISMATCH,
  COMPAT_MATCH,
  I18nHostError,
  createCatalogRuntime,
  createHostIntlAdapter,
  createWasmI18nBridge,
  hydratePage,
  hydratePageIfPresent,
  normalizeExactDecimal,
  parseSsrHtmlDocument,
  probeHostCapabilities,
  renderServerPage,
}} from {adapter_url:?};

const vectors = JSON.parse(await readFile({vectors_path:?}, "utf8"));
const catalogDir = {catalog_dir:?};
const manifest = JSON.parse(await readFile(path.join(catalogDir, "catalogs.json"), "utf8"));
const bundles = {{}};
for (const [loc, file] of Object.entries(manifest.files)) {{
  bundles[loc] = JSON.parse(await readFile(path.join(catalogDir, file), "utf8"));
}}
const catalog = createCatalogRuntime(manifest, bundles);

const wasmBytes = await readFile({wasm_path:?});
const {{ instance }} = await WebAssembly.instantiate(wasmBytes, {{
  trout: {{ print_i64() {{}}, print_f64() {{}}, print_str() {{}}, print_bytes() {{}} }},
}});
const wasmBridge = createWasmI18nBridge(instance);

// Check Wasm negotiate_preset_locale and direction_code_by_index exports directly.
for (let i = 0; i < 5; i++) {{
  assert.equal(Number(instance.exports.negotiate_preset_locale(BigInt(i))), i);
}}
assert.equal(wasmBridge.directionCodeForLocaleIndex(0), 0); // en-US -> ltr
assert.equal(wasmBridge.directionCodeForLocaleIndex(3), 1); // ar-EG -> rtl
assert.equal(wasmBridge.directionCodeForLocaleIndex(99), -1); // invalid

// 1. Pinned host pair SSR -> browser hydration across en-US, fr-FR, ja-JP, ar-EG, pl-PL.
const serverAdapter = createHostIntlAdapter({{ maxCacheEntries: 64 }});
const clientAdapter = createHostIntlAdapter({{ maxCacheEntries: 64 }});
assert.equal(serverAdapter.cacheStats().size, 0, "adapter must be lazy before first render");

for (const c of vectors.page_cases) {{
  const reqCtx = serverAdapter.createRequestContext({{
    locale: c.locale,
    timeZone: c.time_zone,
    calendar: c.calendar,
    numberingSystem: c.numbering_system,
    currency: c.currency,
  }});
  assert.equal(reqCtx.locale, c.locale);
  assert.equal(reqCtx.dir, c.dir);
  assert.equal(reqCtx.calendar, c.calendar);
  assert.equal(reqCtx.numberingSystem, c.numbering_system);
  assert.equal(reqCtx.timeZone, c.time_zone);

  const ssr = renderServerPage({{
    adapter: serverAdapter,
    catalog,
    requestContext: reqCtx,
    pageModel: {{
      customerName: c.customer_name,
      count: c.count,
      amountDecimal: c.amount_decimal,
      currency: c.currency,
      utcInstant: c.utc_instant,
      orderId: c.order_id_i64,
    }},
    wasmBridge,
  }});

  assert.equal(ssr.pluralCategory, c.expected_plural_category, `plural category for ${{c.id}}`);
  assert.equal(ssr.httpHeaders["content-language"], c.locale);
  assert.equal(ssr.httpHeaders["vary"], "Accept-Language");

  // HTML boundary safety: raw </script> or <Grace> must never appear unescaped in HTML.
  assert.equal(ssr.html.includes("<Grace>"), false);
  assert.equal(ssr.html.includes("Camille </script>"), false);

  // Translated placeholder safety: {{count}} inside ja-JP customerName stays literal plain data.
  if (c.locale === "ja-JP") {{
    assert.ok(ssr.slots.title.includes("{{count}}"), "user placeholder braces must stay literal data");
  }}

  for (const [slot, substr] of Object.entries(c.expected_substrings)) {{
    assert.ok(
      ssr.slots[slot].includes(substr),
      `expected slot ${{slot}} (${{JSON.stringify(ssr.slots[slot])}}) to include ${{JSON.stringify(substr)}} for ${{c.id}}`
    );
  }}

  // French currency spacing invariant (U+202F NNBSP grouping and U+00A0 NBSP before €).
  if (c.require_french_currency_spacing) {{
    assert.ok(
      ssr.slots.currency.includes("\u202f") || ssr.slots.currency.includes("\u00a0"),
      `French currency must preserve non-breaking spacing: ${{JSON.stringify(ssr.slots.currency)}}`
    );
    assert.ok(
      ssr.slots.currency.includes("\u00a0€"),
      `French currency must preserve NBSP before euro sign: ${{JSON.stringify(ssr.slots.currency)}}`
    );
  }}

  // Hydrate into simulated browser DOM and verify zero drift & zero mutations.
  const dom = parseSsrHtmlDocument(ssr.html);
  const hydrated = hydratePage({{
    document: dom,
    adapter: clientAdapter,
    catalog,
    wasmBridge,
  }});
  assert.equal(hydrated.status, "hydrated", `hydration failed for ${{c.id}}: ${{hydrated.reason}}`);
  assert.equal(hydrated.compatibilityCode, COMPAT_MATCH);
  assert.equal(hydrated.lang, c.locale);
  assert.equal(hydrated.dir, c.dir);
  assert.deepEqual(hydrated.slots, ssr.slots);
  assert.equal(dom.totalSlotMutations(), 0, "pinned host pair must cause zero DOM mutations");
}}

// 2. DST-boundary times (spring-forward gap + fall-back overlap).
for (const dst of vectors.dst_boundary_cases) {{
  const ctx = serverAdapter.createRequestContext({{
    locale: dst.locale,
    timeZone: dst.time_zone,
    calendar: dst.calendar,
    numberingSystem: dst.numbering_system,
  }});
  const before = serverAdapter.formatDate(ctx, dst.before_utc);
  const after = serverAdapter.formatDate(ctx, dst.after_utc);
  assert.notEqual(before, after, `DST instants must format distinctly for ${{dst.id}}`);
  assert.ok(before.includes(dst.before_must_contain), `${{dst.id}} before: ${{before}}`);
  assert.ok(after.includes(dst.after_must_contain), `${{dst.id}} after: ${{after}}`);
  if (dst.before_hour_marker) assert.ok(before.includes(dst.before_hour_marker));
  if (dst.after_hour_marker) assert.ok(after.includes(dst.after_hour_marker));
}}

// 3. Large integers (> 2^53) preserved bit-for-bit across Wasm i64 <-> BigInt <-> Intl.
for (const big of vectors.large_integer_cases) {{
  const sum = wasmBridge.exactI64Add(BigInt(big.wasm_base), BigInt(big.wasm_delta));
  assert.equal(sum.toString(10), big.decimal_str);
  const echoed = wasmBridge.exactI64Roundtrip(sum);
  assert.equal(echoed.toString(10), big.decimal_str);

  const enCtx = serverAdapter.createRequestContext({{ locale: "en-US", timeZone: "UTC" }});
  const plCtx = serverAdapter.createRequestContext({{ locale: "pl-PL", timeZone: "UTC" }});
  const arCtx = serverAdapter.createRequestContext({{ locale: "ar-EG", timeZone: "UTC", numberingSystem: "arab" }});

  assert.equal(
    serverAdapter.formatDecimal(enCtx, echoed, {{ useGrouping: false }}),
    big.decimal_str,
    "exact decimal formatting must preserve every digit above 2^53"
  );
  assert.equal(serverAdapter.selectPlural(enCtx, "cardinal", echoed), big.en_plural_category);
  assert.equal(serverAdapter.selectPlural(plCtx, "cardinal", echoed), big.pl_plural_category);
  assert.equal(serverAdapter.selectPlural(arCtx, "cardinal", echoed), big.ar_plural_category);
}}
// Reject lossy JS Number > MAX_SAFE_INTEGER explicitly.
assert.throws(
  () => normalizeExactDecimal(9007199254740993),
  (err) => err instanceof I18nHostError && err.code === "InvalidDecimal"
);

// 4. Unsupported options and missing locale data (no silent host-default fallback).
for (const bad of vectors.unsupported_option_cases) {{
  assert.throws(
    () =>
      probeHostCapabilities({{
        locale: bad.locale,
        timeZone: bad.time_zone,
        calendar: bad.calendar,
        numberingSystem: bad.numbering_system,
      }}),
    (err) => err instanceof I18nHostError && err.code === bad.expected_error,
    `expected ${{bad.expected_error}} for ${{bad.id}}`
  );
}}

// Mocked host missing ar-EG data that would silently fall back to en-US.
const missingArIntl = {{
  getCanonicalLocales: Intl.getCanonicalLocales.bind(Intl),
  NumberFormat: Object.assign(
    function MockNF(_loc, opts) {{
      return new Intl.NumberFormat("en-US", opts);
    }},
    {{ supportedLocalesOf: () => [] }}
  ),
  DateTimeFormat: Object.assign(
    function MockDTF(_loc, opts) {{
      return new Intl.DateTimeFormat("en-US", opts);
    }},
    {{ supportedLocalesOf: () => [] }}
  ),
  PluralRules: Intl.PluralRules,
  Collator: Intl.Collator,
}};
assert.throws(
  () =>
    probeHostCapabilities({{
      locale: "ar-EG",
      timeZone: "Africa/Cairo",
      calendar: "gregory",
      numberingSystem: "arab",
      intl: missingArIntl,
    }}),
  (err) => err instanceof I18nHostError && err.code === "MissingData"
);

// 5. Concurrent requests with isolated per-request settings and bounded LRU cache.
const boundedAdapter = createHostIntlAdapter({{ maxCacheEntries: 8 }});
const concurrentTasks = [];
for (let round = 0; round < 5; round++) {{
  for (const c of vectors.page_cases) {{
    concurrentTasks.push(
      (async () => {{
        await Promise.resolve();
        const ctx = boundedAdapter.createRequestContext({{
          locale: c.locale,
          timeZone: c.time_zone,
          calendar: c.calendar,
          numberingSystem: c.numbering_system,
          currency: c.currency,
        }});
        await Promise.resolve();
        const ssr = renderServerPage({{
          adapter: boundedAdapter,
          catalog,
          requestContext: ctx,
          pageModel: {{
            customerName: c.customer_name,
            count: c.count,
            amountDecimal: c.amount_decimal,
            currency: c.currency,
            utcInstant: c.utc_instant,
            orderId: c.order_id_i64,
          }},
          wasmBridge,
        }});
        return {{ c, ssr }};
      }})()
    );
  }}
}}
const concurrentResults = await Promise.all(concurrentTasks);
for (const {{ c, ssr }} of concurrentResults) {{
  assert.equal(ssr.state.locale, c.locale);
  assert.equal(ssr.state.dir, c.dir);
  assert.equal(ssr.state.time_zone, c.time_zone);
  assert.equal(ssr.state.numbering_system, c.numbering_system);
  assert.ok(ssr.slots.title.includes(c.expected_substrings.title));
  assert.ok(ssr.slots.currency.includes(c.expected_substrings.currency));
}}
const boundedStats = boundedAdapter.cacheStats();
assert.ok(boundedStats.size <= 8, `cache must stay bounded at <= 8, got ${{boundedStats.size}}`);
assert.ok(boundedStats.evictions > 0, "expected bounded LRU evictions across 5 locales");
assert.ok(boundedStats.hits > 0, "expected formatter cache hits");

// 6. Intentional host-data mismatch, contract mismatch, and capability mismatch preserve SSR.
const frCase = vectors.page_cases.find((x) => x.locale === "fr-FR");
const frCtx = serverAdapter.createRequestContext({{
  locale: frCase.locale,
  timeZone: frCase.time_zone,
  calendar: frCase.calendar,
  numberingSystem: frCase.numbering_system,
  currency: frCase.currency,
}});
const frSsr = renderServerPage({{
  adapter: serverAdapter,
  catalog,
  requestContext: frCtx,
  pageModel: {{
    customerName: frCase.customer_name,
    count: frCase.count,
    amountDecimal: frCase.amount_decimal,
    currency: frCase.currency,
    utcInstant: frCase.utc_instant,
    orderId: frCase.order_id_i64,
  }},
  wasmBridge,
}});

// 6a. Simulated browser ICU drift (different space in fr-FR currency -> different fingerprint).
const driftedIntl = {{
  getCanonicalLocales: Intl.getCanonicalLocales.bind(Intl),
  NumberFormat: Object.assign(
    function DriftedNF(loc, opts) {{
      const real = new Intl.NumberFormat(loc, opts);
      return {{
        resolvedOptions: () => real.resolvedOptions(),
        format: (v) => real.format(v).replace(/\u202f/g, " "),
      }};
    }},
    {{ supportedLocalesOf: Intl.NumberFormat.supportedLocalesOf.bind(Intl.NumberFormat) }}
  ),
  DateTimeFormat: Intl.DateTimeFormat,
  PluralRules: Intl.PluralRules,
  Collator: Intl.Collator,
}};
const driftedAdapter = createHostIntlAdapter({{
  maxCacheEntries: 16,
  intl: driftedIntl,
  dataVersion: "browser-icu-70.1-drifted",
}});
const driftedDom = parseSsrHtmlDocument(frSsr.html);
const driftedRes = hydratePage({{
  document: driftedDom,
  adapter: driftedAdapter,
  catalog,
  wasmBridge,
}});
assert.equal(driftedRes.status, "preserved_ssr");
assert.equal(driftedRes.reason, "host_data_mismatch");
assert.equal(driftedRes.compatibilityCode, COMPAT_DATA_MISMATCH);
assert.equal(driftedDom.totalSlotMutations(), 0, "SSR text must not be overwritten on drift");
assert.deepEqual(driftedRes.slots, frSsr.slots, "preserved slots must match SSR verbatim");
assert.equal(driftedRes.lang, "fr-FR");
assert.equal(driftedRes.dir, "ltr");
assert.notEqual(driftedRes.clientFingerprint, frSsr.state.host_data_fingerprint);

// 6b. Contract version mismatch (server v2.0 vs client v1.0).
const v2Html = frSsr.html.replace('"major":1,"minor":0', '"major":2,"minor":0');
const v2Dom = parseSsrHtmlDocument(v2Html);
const v2Res = hydratePage({{
  document: v2Dom,
  adapter: clientAdapter,
  catalog,
  wasmBridge,
}});
assert.equal(v2Res.status, "preserved_ssr");
assert.equal(v2Res.reason, "contract_mismatch");
assert.equal(v2Res.compatibilityCode, COMPAT_CONTRACT_MISMATCH);
assert.equal(v2Dom.totalSlotMutations(), 0);

// 6c. Missing client capability (client lacks CAP_CURRENCY).
const noCurIntl = {{
  getCanonicalLocales: Intl.getCanonicalLocales.bind(Intl),
  NumberFormat: Object.assign(
    function NoCurNF(loc, opts) {{
      if (opts && opts.style === "currency") throw new RangeError("currency disabled");
      return new Intl.NumberFormat(loc, opts);
    }},
    {{ supportedLocalesOf: Intl.NumberFormat.supportedLocalesOf.bind(Intl.NumberFormat) }}
  ),
  DateTimeFormat: Intl.DateTimeFormat,
  PluralRules: Intl.PluralRules,
  Collator: Intl.Collator,
}};
const noCurAdapter = createHostIntlAdapter({{ intl: noCurIntl }});
const noCurDom = parseSsrHtmlDocument(frSsr.html);
const noCurRes = hydratePage({{
  document: noCurDom,
  adapter: noCurAdapter,
  catalog,
  wasmBridge,
}});
assert.equal(noCurRes.status, "preserved_ssr");
assert.equal(noCurRes.reason, "capability_mismatch");
assert.equal(noCurRes.compatibilityCode, COMPAT_CAPABILITY_MISMATCH);
assert.ok((noCurRes.mismatches[0].missingFlags & CAP_CURRENCY) === CAP_CURRENCY);
assert.equal(noCurDom.totalSlotMutations(), 0);

// 7. Unrelated page initializes zero formatters and zero catalogs.
let adapterBuilt = 0;
let catalogBuilt = 0;
const skipped = hydratePageIfPresent({{
  html: "<!doctype html><html lang=\"en\"><body><h1>Unrelated static page</h1></body></html>",
  getAdapter: () => {{
    adapterBuilt += 1;
    return createHostIntlAdapter();
  }},
  getCatalog: () => {{
    catalogBuilt += 1;
    return catalog;
  }},
}});
assert.equal(skipped.status, "skipped_no_i18n");
assert.equal(adapterBuilt, 0);
assert.equal(catalogBuilt, 0);

console.log("ALL_299_CHECKS_PASSED");
"#,
        adapter_url = adapter_url,
        vectors_path = vectors_path.display().to_string(),
        catalog_dir = catalog_dir.display().to_string(),
        wasm_path = wasm_path.display().to_string(),
    );

    fs::write(&harness_path, harness).expect("write node harness");
    let run_out = Command::new("node")
        .arg(&harness_path)
        .output()
        .expect("run node verification harness");
    assert!(
        run_out.status.success(),
        "node #299 verification failed: stdout={} stderr={}",
        String::from_utf8_lossy(&run_out.stdout),
        String::from_utf8_lossy(&run_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&run_out.stdout).contains("ALL_299_CHECKS_PASSED"),
        "expected ALL_299_CHECKS_PASSED marker"
    );
}

#[test]
fn pure_trout_has_zero_js_imports_and_unrelated_builds_omit_web_i18n() {
    let root = repo_root();

    // Verify all pure Trout std/i18n modules have zero JS imports and std/i18n.tr + std/http.tr
    // never pull in std::i18n::web.
    let i18n_files = [
        "std/i18n.tr",
        "std/i18n/tag.tr",
        "std/i18n/lookup.tr",
        "std/i18n/provider.tr",
        "std/i18n/stub.tr",
        "std/i18n/http.tr",
        "std/i18n/catalog.tr",
        "std/i18n/web.tr",
        "examples/wasm/i18n/page_i18n.tr",
    ];
    for rel in i18n_files {
        let content = fs::read_to_string(root.join(rel)).expect("read trout file");
        assert!(
            !content.contains(".mjs")
                && !content.contains("trout-i18n-intl")
                && !content.contains("wasm_bindgen")
                && !content.contains("extern \"js\""),
            "pure Trout module {rel} must not contain JS adapter imports"
        );
    }

    let facade = fs::read_to_string(root.join("std/i18n.tr")).expect("read std/i18n.tr");
    assert!(!facade.contains("std::i18n::web"));
    let http_core = fs::read_to_string(root.join("std/http.tr")).expect("read std/http.tr");
    assert!(!http_core.contains("std::i18n::web"));

    // Verify an unrelated Trout program emits zero std__i18n__web__ symbols in IR.
    let scratch = NativeScratch::create().expect("scratch");
    let plain = scratch.join("plain.tr");
    fs::write(&plain, "fn main() -> i64 {\n    0\n}\n").expect("write plain.tr");
    let ir_out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["build", "--emit-ir"])
        .arg(&plain)
        .output()
        .expect("emit-ir plain program");
    assert!(
        ir_out.status.success(),
        "emit-ir failed: {}",
        String::from_utf8_lossy(&ir_out.stderr)
    );
    let ir = String::from_utf8_lossy(&ir_out.stdout);
    assert!(
        !ir.contains("std__i18n__web__"),
        "unrelated Trout build must not include std__i18n__web__ symbols"
    );

    // Verify static browser example requires zero native service endpoints.
    let static_html = fs::read_to_string(root.join("examples/wasm/i18n/index.html"))
        .expect("read examples/wasm/i18n/index.html");
    assert!(static_html.contains("../../../web/trout-i18n-intl.mjs"));
    assert!(!static_html.contains("/api/"));
    assert!(!static_html.contains("localhost:"));
}
