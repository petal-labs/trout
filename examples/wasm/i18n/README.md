# Host `Intl` SSR and browser hydration example

This executable example demonstrates Trout's opt-in ECMA-402 `Intl` host adapter ([`web/trout-i18n-intl.mjs`](../../../web/trout-i18n-intl.mjs)) paired with the pure-Trout SSR/hydration contract ([`std/i18n/web.tr`](../../../std/i18n/web.tr)), freestanding WebAssembly ([`page_i18n.tr`](page_i18n.tr)), and the shared `trout.i18n.catalog.v1` page catalog ([`page/catalogs.json`](../../../crates/trout-cli/tests/fixtures/i18n/page/catalogs.json)).

## Run the Node.js SSR + hydration example

Build the freestanding Trout WebAssembly module (zero `trout_rt_*` runtime dependencies, zero JS imports), then execute the SSR + hydration harness from the repository root:

```sh
mkdir -p target
trout build --bin --target wasm32-unknown-unknown -o target/page_i18n.wasm examples/wasm/i18n/page_i18n.tr
node examples/wasm/i18n/ssr_hydrate.mjs target/page_i18n.wasm
```

You can also run the pure-Trout tests inside `page_i18n.tr` on native backends:

```sh
trout test --backend cranelift examples/wasm/i18n/page_i18n.tr
trout test --release examples/wasm/i18n/page_i18n.tr
```

## Run as a static site (no native service)

Serve the repository root with any static HTTP server:

```sh
python3 -m http.server 8000 --bind 127.0.0.1
```

Open `http://127.0.0.1:8000/examples/wasm/i18n/index.html` in a browser. The page loads `web/trout-i18n-intl.mjs` and the static catalog JSON files directly without any backend service, lets you switch across `en-US`, `fr-FR`, `ja-JP`, `ar-EG`, and `pl-PL`, optionally attach `target/page_i18n.wasm`, and toggle an intentional host-data mismatch to observe SSR text preservation.

## Adapter setup, capability fallback, and unrelated pages

- **No silent host-default fallbacks:** `adapter.createRequestContext(...)` validates explicit `locale`, `timeZone`, `calendar`, and `numberingSystem` options against `Intl.*.supportedLocalesOf` and `resolvedOptions()`, failing with typed `MissingData`, `InvalidTimeZone`, or `UnsupportedFeature` errors rather than silently falling back to the host OS locale or time zone.
- **Exact decimals and `i64` > 2⁵³:** Large 64-bit integers cross the Wasm boundary as `BigInt` and are formatted as exact decimal strings via `Intl.NumberFormat.prototype.format(string)` so values such as `9007199254740993` and `9007199254740995` never lose precision.
- **Bounded cache & request isolation:** Formatters are cached in a bounded LRU (`maxCacheEntries`) keyed by complete effective options; each request builds an immutable context without mutating global state.
- **Hydration drift protection:** When the client host's contract version, capabilities, resolved options, or `host_data_fingerprint` differ from the server render, `hydratePage` preserves the server-rendered DOM text, `lang`, and `dir` untouched and reports a structured `preserved_ssr` diagnostic.
- **Zero initialization on unrelated pages:** Call `hydratePageIfPresent(...)` at app boot; pages without `#trout-i18n-hydration` return `skipped_no_i18n` immediately without loading any catalog or constructing any `Intl` formatter.
