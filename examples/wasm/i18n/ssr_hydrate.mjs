// Executable Node.js SSR + browser-hydration example for Trout i18n (#299).
//
// Usage (from repo root):
//   trout build --target wasm32-unknown-unknown -o target/page_i18n.wasm examples/wasm/i18n/page_i18n.tr
//   node examples/wasm/i18n/ssr_hydrate.mjs target/page_i18n.wasm
//
// Or without Wasm (pure JS static/SSR mode):
//   node examples/wasm/i18n/ssr_hydrate.mjs

import { readFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";

import {
  createCatalogRuntime,
  createHostIntlAdapter,
  createWasmI18nBridge,
  hydratePage,
  hydratePageIfPresent,
  renderServerPage,
} from "../../../web/trout-i18n-intl.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "../../..");
const catalogDir = path.join(repoRoot, "crates/trout-cli/tests/fixtures/i18n/page");

async function loadSharedCatalog() {
  const manifest = JSON.parse(await readFile(path.join(catalogDir, "catalogs.json"), "utf8"));
  const bundles = {};
  for (const [locale, relFile] of Object.entries(manifest.files)) {
    bundles[locale] = JSON.parse(await readFile(path.join(catalogDir, relFile), "utf8"));
  }
  return createCatalogRuntime(manifest, bundles);
}

let wasmBridge = null;
if (process.argv[2]) {
  const wasmBytes = await readFile(process.argv[2]);
  const { instance } = await WebAssembly.instantiate(wasmBytes, {
    trout: {
      print_i64() {},
      print_f64() {},
      print_str() {},
      print_bytes() {},
    },
  });
  wasmBridge = createWasmI18nBridge(instance);
}

const catalog = await loadSharedCatalog();
const serverAdapter = createHostIntlAdapter({ maxCacheEntries: 32 });
const clientAdapter = createHostIntlAdapter({ maxCacheEntries: 32 });

const cases = [
  {
    locale: "en-US",
    timeZone: "America/New_York",
    calendar: "gregory",
    numberingSystem: "latn",
    currency: "USD",
    amountDecimal: "1234.50",
    count: "1",
    orderId: "9007199254740993",
    utcInstant: "2026-03-08T07:30:00Z",
    customerName: "Ada & <Grace>",
  },
  {
    locale: "fr-FR",
    timeZone: "Europe/Paris",
    calendar: "gregory",
    numberingSystem: "latn",
    currency: "EUR",
    amountDecimal: "1234.50",
    count: "2",
    orderId: "9007199254740995",
    utcInstant: "2026-03-29T01:30:00Z",
    customerName: "Camille",
  },
  {
    locale: "ja-JP",
    timeZone: "Asia/Tokyo",
    calendar: "gregory",
    numberingSystem: "latn",
    currency: "JPY",
    amountDecimal: "12345",
    count: "3",
    orderId: "9007199254740993",
    utcInstant: "2026-07-15T00:00:00Z",
    customerName: "佐藤",
  },
  {
    locale: "ar-EG",
    timeZone: "Africa/Cairo",
    calendar: "gregory",
    numberingSystem: "arab",
    currency: "EGP",
    amountDecimal: "1234.50",
    count: "5",
    orderId: "9007199254740993",
    utcInstant: "2026-06-15T10:00:00Z",
    customerName: "ليلى",
  },
  {
    locale: "pl-PL",
    timeZone: "Europe/Warsaw",
    calendar: "gregory",
    numberingSystem: "latn",
    currency: "PLN",
    amountDecimal: "1234.50",
    count: "2",
    orderId: "9007199254740995",
    utcInstant: "2026-10-25T00:30:00Z",
    customerName: "Marek",
  },
];

const results = [];
for (const c of cases) {
  const ctx = serverAdapter.createRequestContext(c);
  const ssr = renderServerPage({
    adapter: serverAdapter,
    catalog,
    requestContext: ctx,
    pageModel: c,
    wasmBridge,
  });
  const hydrated = hydratePage({
    html: ssr.html,
    adapter: clientAdapter,
    catalog,
    wasmBridge,
  });
  if (hydrated.status !== "hydrated") {
    throw new Error(`Expected hydrated status for ${c.locale}, got ${hydrated.status} (${hydrated.reason})`);
  }
  results.push({
    locale: hydrated.locale,
    dir: hydrated.dir,
    status: hydrated.status,
    slots: hydrated.slots,
  });
}

// Demonstrate intentional host-data mismatch preserving SSR text cleanly.
const frCtx = serverAdapter.createRequestContext(cases[1]);
const frSsr = renderServerPage({
  adapter: serverAdapter,
  catalog,
  requestContext: frCtx,
  pageModel: cases[1],
  wasmBridge,
});
const driftedClient = createHostIntlAdapter({
  maxCacheEntries: 32,
  dataVersion: "simulated-older-browser-icu-72.1",
});
const driftedHydration = hydratePage({
  html: frSsr.html,
  adapter: driftedClient,
  catalog,
  wasmBridge,
});
if (driftedHydration.status !== "preserved_ssr") {
  throw new Error(`Expected preserved_ssr on host-data mismatch, got ${driftedHydration.status}`);
}

// Demonstrate zero catalog/formatter initialization on an unrelated page.
let unrelatedAdapterCalls = 0;
let unrelatedCatalogCalls = 0;
const unrelatedResult = hydratePageIfPresent({
  html: "<!doctype html><html lang=\"en\"><body><h1>About</h1></body></html>",
  getAdapter: () => {
    unrelatedAdapterCalls += 1;
    return clientAdapter;
  },
  getCatalog: () => {
    unrelatedCatalogCalls += 1;
    return catalog;
  },
});
if (
  unrelatedResult.status !== "skipped_no_i18n" ||
  unrelatedAdapterCalls !== 0 ||
  unrelatedCatalogCalls !== 0
) {
  throw new Error("Unrelated page unexpectedly initialized i18n adapter or catalog");
}

console.log(
  JSON.stringify(
    {
      wasmAttached: Boolean(wasmBridge),
      hydratedPages: results,
      driftedHydration: {
        status: driftedHydration.status,
        reason: driftedHydration.reason,
        preservedCurrency: driftedHydration.slots.currency,
      },
      unrelatedPage: unrelatedResult,
      serverCache: serverAdapter.cacheStats(),
      clientCache: clientAdapter.cacheStats(),
    },
    null,
    2
  )
);
