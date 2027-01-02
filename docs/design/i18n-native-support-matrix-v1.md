# Native Locale Support Matrix, Host Parity, Data Refresh & Footprint (`#306` / `#294`)

This document is the cumulative qualification report for Trout's opt-in native locale series (`#294`: N01 `#301` through N06 `#306`). Its machine-readable companion is [`docs/design/i18n-native-qualification-v1.json`](i18n-native-qualification-v1.json), verified offline by [`ci/check_i18n_native_qualification.py`](../../ci/check_i18n_native_qualification.py) and [`crates/trout-cli/tests/std_i18n_native_qualification.rs`](../../crates/trout-cli/tests/std_i18n_native_qualification.rs).

## 1. Provider & Pinned Data Inventory

| Property | Pinned Value | Provenance / Verification |
| --- | --- | --- |
| Contract version | `trout.i18n.contract.v1` (`1.0`) | [`std/i18n/provider.tr`](../../std/i18n/provider.tr) |
| Native provider | `std::i18n::native::NativeProvider` + `std::i18n::tz::TzProvider` + `std::i18n::collation` | Pure Trout, `#![forbid(unsafe_code)]`, 0 external crates |
| CLDR release & schema | CLDR `48.0` / Unicode `17.0.0` (`TRLD1 v1.0`, `feature_flags: 222`) | [`data/i18n/cldr-48-manifest.json`](../../data/i18n/cldr-48-manifest.json) (`7,613 bytes`, `sha256: 0eed5ea195e1e67485bbc925b1e7825a32c66422911b93cdffc9250a33e502ca`) |
| IANA tzdb release & schema | IANA tzdb `2026e` (`TRTZ1 v1.0`, horizon `1900..=2100`, 10 zones, 1,165 transitions, 16 aliases) | [`data/i18n/tzdb-2026e-manifest.json`](../../data/i18n/tzdb-2026e-manifest.json) (`15,607 bytes`, `sha256: f20910047c723d817dc5aba1df8312826d4cdba9b0245b17858da9798ffe0479`) |
| Combined `.rodata` payload | **`23,220 bytes`** (`<= 65,536 bytes` budget across N01–N05) | Zero runtime network access, zero ambient OS locale/TZ reads |
| Data licenses | `Unicode-3.0` ([`data/i18n/LICENSE.txt`](../../data/i18n/LICENSE.txt)) · Public Domain ([`data/i18n/TZDB-LICENSE.txt`](../../data/i18n/TZDB-LICENSE.txt)) | Verified present & non-empty in offline CI gate |

## 2. Platform Qualification Matrix

| Target | Status | Backends Verified | Features Qualified | Explicit Blocker / Notes |
| --- | --- | --- | --- | --- |
| Linux x86-64 (`x86_64-unknown-linux-gnu`) | **Qualified** | Cranelift, LLVM `--release` | N01 provider/data, N02 decimals/currency/plurals, N03 tzdb, N04 Gregorian dates/times, N05 locale casing & collation, N06 parity/rollback | Verified under conflicting `LC_ALL=de_DE.UTF-8`, `LANG=tr_TR.UTF-8`, `TZ=Pacific/Auckland`. |
| Freestanding WebAssembly (`wasm32-unknown-unknown`) | **Qualified (Pure Subset)** | LLVM Wasm32 | Pure-Trout N01–N05 modules (no OS/JS/WASI host required) | Verified live in `std_i18n_tz.rs` and `#292` freestanding Wasm tests. |
| Apple Silicon (`aarch64-apple-darwin`) | **Blocked (No Runner)** | — | — | Pure-Trout implementation has zero OS/FFI/ambient-locale code; live Darwin execution evidence requires an Apple Silicon CI runner unavailable in this Linux devbox. |
| Windows x64 (`x86_64-pc-windows-msvc`) | **Blocked (No Runner)** | — | — | Pure-Trout implementation has zero OS/FFI/ambient-locale code; live Win32 execution evidence requires a Windows x64 CI runner unavailable in this Linux devbox. |

## 3. Approved 6-Locale Support Matrix

Every approved locale is tested with positive, fallback (e.g. `Asia/Kathmandu` `+5:45` numeric offset fallback), and fail-closed unsupported-operation cases in [`std_i18n_native_qualification.rs`](../../crates/trout-cli/tests/std_i18n_native_qualification.rs):

| Locale | Dir | Calendar | Numbering | Grouping / Decimal | Min Grouping | Default Currency | Plural Rule | Hour Cycle | Reference Zones | Case / Collation Profile |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `en-US` | `ltr` | `gregory` | `latn` | `,` / `.` | `1` | `USD` (`$1,234.50`) | `en` (`one`, `other`) | `h12` | `UTC`, `America/New_York`, `America/Los_Angeles` | `default` / `root` |
| `fr-FR` | `ltr` | `gregory` | `latn` | `U+202F` (NNBSP) / `,` | `1` | `EUR` (`1\u202f234,50\u00a0€`) | `fr` (`one`, `other`) | `h23` | `UTC`, `Europe/Paris`, `America/New_York` | `default` / `fr` |
| `tr-TR` | `ltr` | `gregory` | `latn` | `.` / `,` | `1` | `TRY` (`₺1.234,50`) | `tr` (`one`, `other`) | `h23` | `UTC`, `Europe/Istanbul` | `turkish` (`İ`/`ı`) / `tr` |
| `ar-EG` | `rtl` | `gregory` | `arab` (`٠`–`٩`) | `U+066C` / `U+066B` | `1` | `EGP` (`\u200f١٬٢٣٤٫٥٠\u00a0ج.م.\u200f`) | `ar` (6 categories) | `h12` | `UTC`, `Africa/Cairo` | `default` / `ar` |
| `pl-PL` | `ltr` | `gregory` | `latn` | `U+00A0` (NBSP) / `,` | `2` | `PLN` (`1234,50\u00a0zł`) | `pl` (`one`, `few`, `many`, `other`) | `h23` | `UTC`, `Europe/Warsaw` | `default` / `pl` |
| `ja-JP` | `ltr` | `gregory` | `latn` | `,` / `.` | `1` | `JPY` (`￥1,235`, 0 dp) | `ja` (`other`) | `h23` | `UTC`, `Asia/Tokyo` | `default` / `ja` |

*(Opt-in `fr-CA` -> `fr-FR` parent closure and backward-secondary collation profile are also supported via `--locales fr-CA`.)*

### Explicit Exclusions (Fail Closed)

- Non-Gregorian calendars (`japanese`, `islamic`, `hebrew`, `buddhism`, `iso8601`) -> `Err(provider::UnsupportedFeature)`
- `CurrencyDisplay::CurrencyName` (long localized currency names) -> `Err(provider::UnsupportedFeature)`
- Unsupported `-u-co-` collation tailorings (`phonebk`, `pinyin`, `stroke`, `emoji`) -> `Err(provider::UnsupportedFeature)`
- Full 100k-entry DUCET / Han stroke-radical CJK tables -> out of `<= 64 KB` `.rodata` budget
- Ordinal plurals, relative-time, list, and unit formatters -> not part of `#294` v1.0
- Ambient OS locale (`LC_ALL`/`LANG`), OS timezone (`TZ`), and runtime network downloads -> explicitly forbidden

## 4. Host (`#299`) vs Native (`#294`) Parity & Reviewed Exceptions

Under matching pinned data (**CLDR `48.0` / ICU `78.3` + IANA tzdb `2026e`**), [`std_i18n_native_qualification.rs`](../../crates/trout-cli/tests/std_i18n_native_qualification.rs) runs every case of `#299`'s [`host-intl-v1-vectors.json`](../../crates/trout-cli/tests/fixtures/i18n/host-intl-v1-vectors.json) (`page_cases` + `dst_boundary_cases`) and `#298`'s compiled [`page/catalogs.json`](../../crates/trout-cli/tests/fixtures/i18n/page/catalogs.json) through BOTH `NativeProvider` and Node's [`web/trout-i18n-intl.mjs`](../../web/trout-i18n-intl.mjs) adapter:

- **Exact byte-for-byte parity (zero spacing or bidi normalization):**
  - Zoned Gregorian dates (`DateStyleMedium` + `TimeStyleLong`) across all 5 shared locales (`en-US`, `fr-FR`, `ja-JP`, `ar-EG`, `pl-PL`) and DST boundaries.
  - Currencies (`$1,234.50`, `1\u202f234,50\u00a0€`, `￥12,345`, `\u200f١٬٢٣٤٫٥٠\u00a0ج.م.\u200f`, `1234,50\u00a0zł`), preserving `U+202F`, `U+00A0`, `U+200F`, and Arabic-Indic digits verbatim.
  - Exact decimals & large `i64` IDs (`9007199254740993`, `٩٠٠٧١٩٩٢٥٤٧٤٠٩٩٣`) and cardinal plural categories (`one`, `other`, `few`).
  - Compiled `#298` catalog messages `order.total` and `order.summary`.
- **Reviewed Exceptions (2 narrow option-default differences with explicit expiry conditions):**
  1. **`catalog-default-date-seconds-vs-ecma402`:** Compiled `#298` catalog `{date}` placeholders invoke `LocaleProvider::format_date` with `provider::default_date_options()` (`DateStyleMedium` + `TimeStyleShort` + `TzNameShort`, omitting seconds), whereas ECMA-402 forbids combining `dateStyle`/`timeStyle` with `timeZoneName` so `#299`'s JS adapter defaults to `DateStyleMedium` + `TimeStyleLong` (with seconds).
     - *Semantic check:* Under matching options (`DateStyleMedium` + `TimeStyleLong` + `TzNameNone`), `NativeProvider` and `#299` match byte-for-byte.
     - *Expiry condition:* Revisit when ECMA-402 allows combining `dateStyle`/`timeStyle` with `timeZoneName` or if Trout's catalog `default_date_options()` switches to `TimeStyleLong`.
  2. **`catalog-int-grouping-vs-web-adapter`:** Compiled `#298` catalog `{int}` placeholders (`std/i18n/catalog.tr` `MsgInt`) use `default_decimal_options()` (`GroupingAuto`, `max_fraction_digits = 0`), whereas `#299`'s JS adapter formats `pType === "int"` with `useGrouping: false` so order IDs omit grouping separators.
     - *Semantic check:* Under matching grouping options (both ungrouped `REF` and grouped `CAT_REF` verified across all 5 locales), outputs match byte-for-byte including NNBSP (`U+202F`), NBSP (`U+00A0`), and Arabic-Indic `U+066C` separators.
     - *Expiry condition:* Revisit if `catalog.v2` introduces distinct `int` vs `id` placeholder kinds or standardizes `MsgInt` grouping across `#298` and `#299`.

## 5. Cumulative Data & Stripped Binary Footprint (Linux x86-64, LLVM `--release`)

Measured on `x86_64-unknown-linux-gnu` (`trout build --release` + `strip`):

### Immutable Bundle Sizes (Feature-by-Feature)

| Bundle Configuration | Bytes | Notes |
| --- | ---: | --- |
| CLDR: 1 locale (`en-US`), `decimals` only | `141 B` | Minimal single-operation subset |
| CLDR: 2 locales (`fr-CA` -> parent `fr-FR`), `decimals,currency` | `541 B` | Automatic parent-locale closure |
| CLDR: 6 locales, `decimals` only | `631 B` | |
| CLDR: 6 locales, `decimals,currency,plurals` (N01–N02) | `1,569 B` | |
| CLDR: 6 locales, `+dates` (N04) | `7,612 B` | Adds localized weekday/month/pattern/zone names |
| CLDR: 6 locales, full N01–N05 (`+collation,casing`, `feature_flags: 222`) | `7,613 B` | Only `+1 B` header flag width over N04 |
| tzdb: 1 zone (`UTC`) | `180 B` | Unused zones & aliases omitted |
| tzdb: 2 zones (`UTC`, `Asia/Kathmandu`) | `323 B` | |
| tzdb: 10 zones (default `2026e`, 1,165 transitions, 16 aliases) | `15,607 B` | |
| **Combined Default N01–N05 `.rodata` (6 locales + 10 zones)** | **`23,220 B`** | **35.4% of 65,536 B budget** |

### Stripped Release Binary Sizes

| Program Profile | Release Size | Stripped Size | Native CLDR/tzdb Retained |
| --- | ---: | ---: | --- |
| Zero providers (`fn main() -> i64 { 0 }`) | `672 B` | `520 B` | `0 B` (verified via `--emit-ir`) |
| Data-disabled control (`native_provider_disabled()`) | `672 B` | `520 B` | `0 B` (constant-folded away by LLVM) |
| Portable `#292` only (`std::i18n` + `StubProvider`, zero `#294`) | `13,808 B` | `9,752 B` | `0 B` (portable i18n remains 100% independent) |
| Native 1-locale (`en-US`, `decimals` only, `141 B` bundle) | `25,064 B` | `19,088 B` | `141 B` CLDR only |
| Full native showcase (`examples/runnable/i18n_native_showcase.tr`, all 6 locales + 10 zones + N01–N05 + Unicode NFD) | `157,496 B` | `136,520 B` | `23,220 B` CLDR + tzdb + Unicode 17.0.0 tables |

## 6. Offline Data Refresh, Cache Invalidation, and Rollback Runbook

All regeneration and qualification checks run **100% offline** with zero network downloads:

1. **Refresh CLDR or tzdb data offline:**
   ```sh
   python3 ci/generate-cldr-data.py --input path/to/new-cldr-subset.json
   python3 ci/generate-tzdb-data.py --source path/to/new-tzdb-subset.json
   python3 ci/check_i18n_native_qualification.py --emit-matrix
   ```
2. **Cache & Sort-Key Invalidation Guarantees:**
   - Every [`collation::SortKey`](../../std/i18n/collation.tr) embeds `cldr_version`, `unicode_version`, `locale`, `collation_profile`, all `CollationOptions`, and a 64-bit FNV-1a fingerprint. Comparing persisted sort keys from an older CLDR release (`48.0`) against a refreshed release (`48.1-sim`) fails closed with `Err(provider::IncompatibleContractVersion)`, forcing deterministic regeneration rather than silent mis-ordering.
   - [`native::DatePatternCache`](../../std/i18n/native.tr) is caller-owned (`1 <= capacity <= 8`, FIFO eviction, zero mutable globals); callers drop/recreate per bundle reload.
   - Schema major mismatches (`TRLD1` v2, `TRTZ1` v2), truncated bundles, or corrupted checksums fail closed with zero partial state (`IncompatibleContractVersion`, `MissingData`, `InvalidInput`, `TzIncompatibleSchema`).
3. **Rollback Procedure:**
   - Restore the pinned source JSON (`git checkout -- data/i18n/cldr-48-subset.json data/i18n/tzdb-2026e-subset.json`) and re-run:
     ```sh
     python3 ci/generate-cldr-data.py
     python3 ci/generate-tzdb-data.py
     python3 ci/check_i18n_native_qualification.py
     ```
   - Verified in [`std_i18n_native_qualification.rs`](../../crates/trout-cli/tests/std_i18n_native_qualification.rs) and [`ci/check_i18n_native_qualification.py`](../../ci/check_i18n_native_qualification.py) to restore exact bit-for-bit SHA-256 digests (`0eed5ea195e1e67485bbc925b1e7825a32c66422911b93cdffc9250a33e502ca` and `f20910047c723d817dc5aba1df8312826d4cdba9b0245b17858da9798ffe0479`).

## 7. Runnable Example & CI Verification Commands

- Multi-locale / multi-zone showcase (switches all 6 locales & zones for the same timestamp, count, and price without mutating process state): [`examples/runnable/i18n_native_showcase.tr`](../../examples/runnable/i18n_native_showcase.tr)
- Offline native CI smoke & mutation gate: `python3 ci/check_i18n_native_qualification.py`
- Offline portable `#292` CI gate: `python3 ci/check_i18n_qualification.py`
- Full native Rust test suites:
  ```sh
  cargo test --locked -p trout-cli \
    --test std_i18n_native \
    --test std_i18n_native_numbers \
    --test std_i18n_tz \
    --test std_i18n_native_dates \
    --test std_i18n_native_collation \
    --test std_i18n_native_qualification
  ```
