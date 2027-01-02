# Host `Intl` Adapter, Server Rendering, and Browser Hydration (`trout.i18n.hydration.v1`, #299)

This document specifies Trout's optional JavaScript host adapter over [ECMA-402 `Intl`](https://tc39.es/ecma402/) ([`web/trout-i18n-intl.mjs`](../../web/trout-i18n-intl.mjs)) and its pure-Trout SSR/hydration companion module ([`std/i18n/web.tr`](../../std/i18n/web.tr)). It implements the same [I01 provider contract](i18n-contract-v1.md) (`trout.i18n.contract.v1`, v1.0) and [I04 message catalog format](i18n-catalog-v1.md) (`trout.i18n.catalog.v1`) across Node.js server rendering and browser hydration.

## 1. Module Boundary and Isolation

- **Pure Trout stays JS-free:** `std/i18n.tr`, `std/i18n/tag.tr`, `std/i18n/lookup.tr`, `std/i18n/provider.tr`, `std/i18n/stub.tr`, `std/i18n/http.tr`, `std/i18n/catalog.tr`, and `std/i18n/web.tr` contain zero JavaScript imports and zero ambient host locale or time-zone lookups.
- **Strictly opt-in:** `std/i18n/web.tr` is not imported by `std/i18n.tr` or `std/http.tr`. Programs that do not import `std::i18n::web` emit zero `std__i18n__web__` symbols.
- **Zero initialization on unrelated pages:** Importing `web/trout-i18n-intl.mjs` allocates zero `Intl` formatters and loads zero message catalogs. Multi-page apps call `hydratePageIfPresent(...)`, which checks for `<script id="trout-i18n-hydration">` first and returns `skipped_no_i18n` without instantiating an adapter or loading any catalog on pages that do not opt in.
- **Static build output requires no native service:** A static HTML bundle referencing `web/trout-i18n-intl.mjs`, static catalog JSON files, and an optional freestanding `wasm32-unknown-unknown` binary runs purely in the browser over static file hosting (see [`examples/wasm/i18n/index.html`](../../examples/wasm/i18n/index.html)).

## 2. Hydration Payload (`trout.i18n.hydration.v1`)

Server rendering emits:

1. Explicit document attributes `<html lang="<resolved-locale>" dir="ltr|rtl">`.
2. Plain-text catalog slots escaped strictly at the HTML boundary via `escape_html_boundary` inside `data-i18n-slot="..."` elements.
3. A script-safe JSON block (`<`, `>`, `&` escaped as `\u003c`, `\u003e`, `\u0026`) in `<script id="trout-i18n-hydration" type="application/json">` carrying:
   - `schema`: `"trout.i18n.hydration.v1"`
   - `contract`: `{ "major": 1, "minor": 0 }`
   - `catalog_id`: catalog identifier (e.g. `"order_page"`)
   - `locale`, `dir`, `calendar`, `numbering_system`, `time_zone`: complete resolved request context
   - `capabilities`: `{ "kind": "host_intl", "flags": <bitmask>, "data_version": "<host-data-version>" }`
   - `host_data_fingerprint`: deterministic 64-bit FNV-1a digest over the resolved options and pinned ECMA-402 `Intl` probe outputs (currency, large decimal, plurals, and DST instants)
   - `preserve_ssr_on_mismatch`: `true` by default
   - `ssr_slots`: plain-text server-rendered slot snapshot

## 3. Capability Probing and No Silent Host-Default Fallbacks

`probeHostCapabilities(...)` (and `std::i18n::web::validate_hydration_state`) reject missing or unsupported options explicitly instead of silently falling back to the host OS locale, time zone, calendar, or numbering system:

| Condition | Typed Error / Outcome | Behavior |
| --- | --- | --- |
| Missing or malformed `timeZone` (e.g. `""`, `"Mars/Olympus_Mons"`, `"../etc/passwd"`) | `InvalidTimeZone` | Fail closed; never read host system time zone |
| Host missing locale data (`supportedLocalesOf` empty or `resolvedOptions().locale` falls back to another language) | `MissingData` | Fail closed; never silently render host-default English |
| Unsupported `calendar` or `numberingSystem` (`resolvedOptions()` differs from requested option) | `UnsupportedFeature` | Fail closed with requested vs resolved diagnostic |
| Contract major/minor incompatibility | `COMPAT_CONTRACT_MISMATCH` (`1`) | Preserve SSR DOM verbatim; return `preserved_ssr` |
| Missing client capability flag (e.g. no `CAP_CURRENCY`) | `COMPAT_CAPABILITY_MISMATCH` (`2`) | Preserve SSR DOM verbatim; report `missingFlags` |
| Resolved option mismatch (`locale`, `calendar`, `numbering_system`, or `time_zone`) | `COMPAT_OPTION_MISMATCH` (`3`) | Preserve SSR DOM verbatim; report option diff |
| Differing host ICU/tzdb data (`host_data_fingerprint` or rendered slot differs) | `COMPAT_DATA_MISMATCH` (`4`) | Preserve SSR DOM verbatim; zero DOM mutations |

## 4. Exact Decimals and `i64` Preservation Across Wasm

- Signed 64-bit integers (`i64`) cross the freestanding WebAssembly boundary as JavaScript `BigInt` values (`page_i18n.tr::exact_i64_roundtrip` / `exact_i64_add`).
- `normalizeExactDecimal` accepts `BigInt` and validated exact decimal strings (`<= 64` digits) and rejects unsafe JS `Number` inputs with `|n| > Number.MAX_SAFE_INTEGER` (`InvalidDecimal`) to prevent silent IEEE-754 precision loss.
- `formatDecimal` and `formatCurrency` pass exact decimal strings directly to `Intl.NumberFormat.prototype.format(string)`, preserving every digit for integers above $2^{53}$ (e.g. `9007199254740993`, `9007199254740995`, `9223372036854775807`, `-9223372036854775808`).
- `selectPlural` preserves exact visible fraction digit counts (`v`) via `minimumFractionDigits`/`maximumFractionDigits` and maps integers above $2^{53}$ to CLDR-equivalent safe numbers (`1000000 + Number(i % 1000000n)`, or `1000000` for exact multiples of $10^6$) so `i % 10`, `i % 100`, `i % 1000`, and `i % 1000000` plural rules remain exact.

## 5. Bounded Formatter Caching and Request Isolation

- `BoundedFormatterCache` enforces a fixed positive `maxEntries` limit (default `64`) with O(1) LRU eviction and `{ size, maxEntries, hits, misses, evictions }` telemetry.
- Cache keys are canonicalized from the **complete effective options** (`kind`, `locale`, `calendar`, `numberingSystem`, `timeZone`, `style`, `currency`, `currencyDisplay`, fraction digits, grouping, date/time styles, hour cycle, collation options).
- Every request creates an immutable `requestContext` (`createRequestContext`), guaranteeing zero ambient global locale or time-zone mutation under concurrent requests.

## 6. Adapter Setup, Executable Example, and Shared Fixtures

See [`examples/wasm/i18n/README.md`](../../examples/wasm/i18n/README.md) for the runnable Node.js SSR + hydration script (`ssr_hydrate.mjs`), freestanding Wasm module (`page_i18n.tr`), and static browser demo (`index.html`).

Shared fixtures coordinated with `#294` / `#306` native provider parity live at:

- Catalog manifest & 5-locale page bundles: [`crates/trout-cli/tests/fixtures/i18n/page/catalogs.json`](../../crates/trout-cli/tests/fixtures/i18n/page/catalogs.json)
- Shared test vectors: [`crates/trout-cli/tests/fixtures/i18n/host-intl-v1-vectors.json`](../../crates/trout-cli/tests/fixtures/i18n/host-intl-v1-vectors.json)
- Integration tests: [`crates/trout-cli/tests/std_i18n_web.rs`](../../crates/trout-cli/tests/std_i18n_web.rs)
