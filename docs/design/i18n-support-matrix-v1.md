# Portable Internationalization Support Matrix, Rendering Evidence, and Troubleshooting (`#300` / `#292`)

This document publishes the tested support matrix, explicit exclusions, pinned-font multilingual rendering evidence, offline CI qualification checks, and troubleshooting guidance for Trout's portable internationalization stack (`#292`: `#295`–`#300`).

> **Strict qualification rule:** No unsupported or unverified surface is marked qualified. Every rendering verdict below is backed by actual rasterized pixel comparisons, ink widths, DOM `Range.getClientRects()` line counts, and grapheme boundary checks — never inferred from function call counts.

## 1. Supported Profiles Matrix

| Profile / Surface | Status | Qualified Scope | Verification Gate |
| --- | --- | --- | --- |
| **Native Cranelift & LLVM release (`std::i18n`)** | **Qualified** | BCP 47 tag parsing & canonicalization (`std::i18n::tag`, IANA `2025-08-25`), RFC 4647 §3.4 lookup & direction (`std::i18n::lookup`), `trout.i18n.contract.v1` v1.0 (`std::i18n::provider`), `StubProvider` / `DisabledProvider` (`std::i18n::stub`). | `cargo test --test std_i18n`, `trout verify --strict` |
| **Native Cranelift & LLVM release (`std::unicode::norm`)** | **Qualified** | Bounded Unicode 17.0.0 NFC, NFD, NFKC, NFKD normalization & quick-check with caller-owned output/scratch pools and `NormLimits`. All 20,034 rows of `NormalizationTest.txt` pass offline. Zero table retention when unused. | `cargo test --test std_unicode_norm` |
| **Native HTTP Negotiation (`std::i18n::http`)** | **Qualified** | Opt-in RFC 9110 §12.5.4 `Accept-Language` parsing, `q=0` exclusions, override precedence, `Content-Language`, `Vary: Accept-Language` merging, `Cache-Control: private` on personalized overrides, zero impact on default `std::http`. | `cargo test --test std_i18n_http` |
| **Typed Message Catalogs (`trout i18n check\|compile`, `std::i18n::catalog`)** | **Qualified** | Compile-time validation (`I18N001`–`I18N012`), deterministic `.rodata` lookup tables, callable typed bindings, Arabic (6-way) & Polish (4-way) cardinal plural operands, fallback chains, exact-capacity bounds, plain-data vs `escape_html_boundary`. | `cargo test --test std_i18n_catalog` |
| **Freestanding WebAssembly (`wasm32-unknown-unknown`)** | **Qualified** | Pure zero-runtime-dependency BCP 47 parsing, RFC 4647 lookup, `select_language_pure`, direction inference, plural operands, hydration compatibility checks, and exact `i64` (> 2⁵³) round-tripping via `BigInt` (`examples/wasm/i18n/page_i18n.tr`). | `std_i18n`, `std_i18n_http`, `std_i18n_catalog`, `std_i18n_web` |
| **Node.js SSR + Static Browser HTML/DOM (`std::i18n::web` + `web/trout-i18n-intl.mjs`)** | **Qualified** | Pinned host-pair SSR + browser hydration across `en-US`, `fr-FR`, `ja-JP`, `ar-EG`, and `pl-PL` preserving exact `text`, `lang`, `dir`, `calendar`, `numbering_system`, `time_zone`; French NNBSP/NBSP currency spacing; DST boundaries; exact decimals & `i64` > 2⁵³; bounded LRU cache; concurrent isolation; SSR text preservation on host-data/version/capability mismatch; static hosting without a native service; zero init on unrelated pages. | `cargo test --test std_i18n_web`, `ci/check_i18n_qualification.py` |
| **Canvas 2D with adapter fixes (`web/trout-i18n-intl.mjs`)** | **Qualified (software/browser Canvas 2D)** | Single- and multi-line rendering using explicit `ctx.direction`, `wrapTextLocaleAware` (`Intl.Segmenter` word + grapheme fallback for unspaced Japanese), and grapheme-aligned caret/selection/IME composition helpers (`moveCaretByGrapheme`, `clampSelectionToGraphemes`). | `ci/qualify_i18n_rendering.py --check` |
| **UI branch Canvas 2D (`packages/trout-ui-web/web/canvas2d.mjs@4f40dcab`)** | **NOT QUALIFIED (excluded)** | Fails unspaced Japanese wrapping (space-only `split(" ")` overflows by 391.2 px), omits explicit `ctx.direction` for RTL Arabic/mixed bidi (50.8%–85.5% pixel diff), and slices caret/selection by UTF-16 code units splitting surrogate pairs, combining marks, and Indic clusters. | Tracked under `#184` / `#198` / `#215` |
| **UI branch WebGPU (`packages/trout-ui-web/web/webgpu.mjs@4f40dcab`)** | **NOT QUALIFIED (excluded)** | Per-code-point atlas loop (`for (const ch of line)`) breaks ZWJ family emoji (7 lookups, 4.1× width, 99.8% pixel diff), flags (1.86× width, 100% pixel diff), Indic conjuncts (1.94× width, 81.7% pixel diff), Arabic joining (1.43× width, 85.8% pixel diff), mixed bidi (85.0% pixel diff), and decomposed accents (39.6% pixel diff). Hardware WebGPU is also unavailable in headless Linux CI. | Tracked under `#184` / `#198` / `#215` |
| **Real hardware GPUs, OS IME, & assistive technology** | **NOT QUALIFIED (excluded)** | Requires physical GPU drivers (NVIDIA/AMD/Intel/Apple), real OS input methods (Kotoeri, Pinyin, Windows IME, IBus/Fcitx), and screen readers (VoiceOver, NVDA, JAWS). | Tracked under `#215` |
| **Offline native CLDR / ICU4X formatting & tzdb** | **Out of portable scope** | Native offline number/currency/date/tzdb/collation provider sits behind the same I01 contract and shared JSON fixtures. | Tracked under `#294` (`#301`–`#306`) |
| **Full ICU MessageFormat 2 / Unicode version migration** | **Explicitly excluded** | Compiled catalogs intentionally disallow arbitrary runtime expressions; Unicode remains pinned at `17.0.0`. | Out of `#292` scope |

## 2. Actual Pinned-Font Multilingual Rendering Evidence

Measured on **Headless Chrome 158.0.8127.36** (`Linux x86_64`, `hardwareWebGpuAvailable: false`, `font-render-hinting=none`) using pinned system fonts (`DejaVu Sans`, `Noto Color Emoji`, `FreeSans`, `Noto Sans CJK JP`). Raw machine-readable evidence is committed at [`docs/design/i18n-rendering-evidence-v1.json`](i18n-rendering-evidence-v1.json) and reproduced via:

```sh
python3 ci/qualify_i18n_rendering.py --check
```

| Fixture Case | Pinned Font (`24px`) | Graphemes / CPs / UTF-16 | `browser_dom` | `canvas2d_adapter_fixed` | `ui` `canvas2d.mjs@4f40dcab` | `ui` `webgpu.mjs@4f40dcab` (vs same-font shaped ref) |
| --- | --- | --- | --- | --- | --- | --- |
| `precomposed_accents` (`Café résumé naïve`) | `DejaVu Sans` | `17 / 17 / 17` | **PASS** (1 line, `ltr`, caret/comp ok) | **PASS** (`224 px` ink, `1543 px` non-zero) | PASS (`0 px` overflow) | **FAIL** (15 lookups, `36.78%` pixel diff — lost kerning) |
| `decomposed_accents` (`Cafe\u0301 …`) | `DejaVu Sans` | `17 / 21 / 21` | **PASS** (1 line, caret snaps cluster) | **PASS** (`0.00%` pixel diff vs precomposed!) | **FAIL** (UTF-16 overlay splits `e+\u0301`) | **FAIL** (19 lookups, `39.56%` pixel diff — detached combining marks) |
| `flag_emoji` (`🇯🇵`) | `Noto Color Emoji` | `1 / 2 / 4` | **PASS** (1 cluster, caret snaps) | **PASS** (`28 px` ink) | **FAIL** (UTF-16 overlay splits RI pair) | **FAIL** (2 lookups, `52 px` = **1.86× width**, `100.0%` pixel diff) |
| `family_zwj_emoji` (`👨‍👩‍👧‍👦`) | `Noto Color Emoji` | `1 / 7 / 11` | **PASS** (1 cluster, caret snaps) | **PASS** (`28 px` ink) | **FAIL** (UTF-16 overlay splits ZWJ/surrogates) | **FAIL** (**7 lookups**, `115 px` = **4.11× width**, `99.8%` pixel diff) |
| `indic_devanagari_clusters` (`क्ष कि नमस्ते`) | `FreeSans` | `7 / 13 / 13` | **PASS** (7 clusters, caret snaps) | **PASS** (`102 px` ink) | **FAIL** (UTF-16 overlay splits `क्ष`) | **FAIL** (11 lookups, `198 px` = **1.94× width**, `81.73%` pixel diff) |
| `arabic_joining` (`مرحبا بالعالم`) | `DejaVu Sans` | `13 / 13 / 13` | **PASS** (`dir=rtl`, 1 line) | **PASS** (`124 px` ink, `dir=rtl`) | **FAIL** (missing `ctx.direction`, `50.8%` pixel diff) | **FAIL** (12 lookups, `177 px` = **1.43× width**, `85.82%` pixel diff) |
| `mixed_rtl_ltr_bidi` (`مرحبا Trout 2027!`) | `DejaVu Sans` | `17 / 17 / 17` | **PASS** (`dir=rtl`, bidi ok) | **PASS** (`197 px` ink, `dir=rtl`) | **FAIL** (missing `ctx.direction`, `85.45%` pixel diff) | **FAIL** (15 lookups, `217 px` = **1.10× width**, `84.98%` pixel diff) |
| `unspaced_japanese_wrap` (`東京の天気は…`, `maxW=180`) | `Noto Sans CJK JP` | `24 / 24 / 24` | **PASS** (**4 visual lines**, comp ok) | **PASS** (**4 lines**, max `168 px <= 180 px`) | **FAIL** (**1 line**, `571.2 px`, **`391.2 px` overflow**) | **FAIL** (**1 line**, **`391.2 px` overflow**, `44.07%` pixel diff) |

### Defect Ownership Links

- **Adapter-level defects fixed here (`#300`):** Added lazy `Intl.Segmenter`-backed `segmentGraphemes`, `graphemeBoundaries`, `snapOffsetToGrapheme`, `moveCaretByGrapheme`, `clampSelectionToGraphemes`, and `wrapTextLocaleAware` to [`web/trout-i18n-intl.mjs`](../../web/trout-i18n-intl.mjs).
- **UI-engine defects tracked with UI work (`#184`, `#198`, `#215`):**
  1. `packages/trout-ui-web/web/webgpu.mjs#L398-L423` must move from per-code-point `for (const ch of line)` atlas lookups to shaped glyph runs (e.g. browser/HarfBuzz run shaping + bidi reordering) before WebGPU complex-script text can be qualified.
  2. `packages/trout-ui-web/web/canvas2d.mjs#L71-L90` and `#L125-L140` must adopt locale-aware line wrapping (`wrapTextLocaleAware`), explicit `ctx.direction` propagation, and grapheme-aligned overlay measurement before Canvas 2D UI text can be qualified for CJK/RTL/complex scripts.
  3. Hardware WebGPU drivers, real OS IME composition, and assistive technology verification remain tracked under `#215`.

## 3. Shared Cross-Provider Fixtures (Available to `#294`)

All portable fixtures live under `crates/trout-cli/tests/fixtures/i18n/` as pure language-independent JSON (zero JS dependencies) so `#294` / `#306` native providers can validate against the exact same vectors:

| Fixture | Schema | Purpose |
| --- | --- | --- |
| [`contract-v1-vectors.json`](../../crates/trout-cli/tests/fixtures/i18n/contract-v1-vectors.json) | `trout.i18n.contract.v1` | BCP 47 parsing, aliases, RFC 4647 truncation, CLDR `catalog_parent`, exact decimals & plural operands |
| [`accept-language-v1-vectors.json`](../../crates/trout-cli/tests/fixtures/i18n/accept-language-v1-vectors.json) | `trout.i18n.http.accept_language.v1` | `Accept-Language` weights, `q=0` exclusions, overrides, `Vary`, `Cache-Control: private` |
| [`catalog-v1-vectors.json`](../../crates/trout-cli/tests/fixtures/i18n/catalog-v1-vectors.json) | `trout.i18n.catalog.vectors.v1` | Arabic/Polish/English/French/Japanese CLDR cardinal plurals and typed rendering |
| [`host-intl-v1-vectors.json`](../../crates/trout-cli/tests/fixtures/i18n/host-intl-v1-vectors.json) | `trout.i18n.host-intl.vectors.v1` | 5-locale SSR/hydration, French currency spacing, DST boundaries, `i64` > 2⁵³, missing locale data |
| [`rendering-v1-vectors.json`](../../crates/trout-cli/tests/fixtures/i18n/rendering-v1-vectors.json) | `trout.i18n.rendering.vectors.v1` | 8 multilingual shaping, normalization, grapheme, wrap, caret, selection, and composition vectors |
| [`page/catalogs.json`](../../crates/trout-cli/tests/fixtures/i18n/page/catalogs.json) | `trout.i18n.catalog.v1` | Shared 5-locale order page catalog (`en-US`, `fr-FR`, `ja-JP`, `ar-EG`, `pl-PL`) |

## 4. Offline CI Gate & End-to-End Sample

Run the cumulative offline qualification gate (catches missing catalog entries `I18N005`, stale Unicode 17.0.0 fixtures, wrong locale selection, hydration drift, and no-use table retention):

```sh
cargo build --locked -p trout-cli
python3 ci/check_i18n_qualification.py
cargo test --locked -p trout-cli --test std_i18n --test std_unicode_norm --test std_i18n_http --test std_i18n_catalog --test std_i18n_web --test std_i18n_qualification
```

Run the cumulative end-to-end sample combining Unicode normalization, grapheme counting, HTTP negotiation, I01 provider formatting, and SSR HTML/hydration:

```sh
trout run examples/runnable/i18n_full_pipeline.tr
```

## 5. Performance Gate Status

Code completeness and functional qualification across `#295`–`#300` are verified above (including `--emit-ir` zero-retention checks confirming unrelated binaries keep zero `std__i18n__*` or `std__unicode__norm__*` symbols, and `hydratePageIfPresent` proving unrelated pages initialize zero formatters and zero catalogs). Controlled multi-host paired trials ($\ge 2$ warm-ups, $\ge 30$ alternating trials across Linux x86-64, Apple Silicon macOS, Windows x64, and real GPU hosts) per the `#292` shared performance gate remain open pending the dedicated end-of-epic benchmark pass.

## 6. Troubleshooting Guide

- **`I18N005` (`missing mandatory translation`) during `trout i18n check`:** A locale file omitted a message marked `"required": true` in `source_locale`. Add the translation or explicitly set `"required": false` in the source bundle when fallback to the parent/source locale is intended.
- **`I18N006` (`invalid placeholder type` / `undeclared placeholder`):** Source placeholders must use one of `text`, `int`, `decimal`, `plural`, `currency`, `date`, and every translation must reference the exact source placeholder names.
- **`InvalidTimeZone` / `MissingData` / `UnsupportedFeature` from `createRequestContext`:** The JS host adapter intentionally refuses silent host-default fallbacks. Pass an explicit canonical IANA time zone (e.g. `"Europe/Paris"`), confirm the host runtime ships ICU data for the locale, and verify requested `calendar` / `numberingSystem` values are supported.
- **`hydratePage` returns `status: "preserved_ssr"` (`host_data_mismatch` / `contract_mismatch` / `capability_mismatch`):** Server and browser hosts differ in contract version, capabilities, resolved options, or ICU/tzdb formatting output. Inspect `result.mismatches` and `serverFingerprint` vs `clientFingerprint`; SSR text is preserved intact to avoid visual drift.
- **`InvalidDecimal` when passing a large integer from JS:** Never pass JS `Number` values above `Number.MAX_SAFE_INTEGER` ($2^{53} - 1$). Pass `BigInt` (returned directly by Wasm `i64` exports) or exact base-10 strings (`"9007199254740993"`).
- **French currency test failing on space mismatch:** `fr-FR` `Intl.NumberFormat` uses narrow no-break space (`U+202F`) for thousands grouping and no-break space (`U+00A0`) before `€`, not ASCII space (`U+0020`).
- **`OutputPoolFull` / `ScratchPoolFull` in `std::unicode::nfc`:** Supply separate caller pools sized for the bounded `NormLimits` budget; inputs already in normalized form (`QcYes`) use zero scratch allocation.
