# Native Locale Provider Selection, Data Manifest, and Platform Matrix (`#301` / `#294`)

This document records the pre-series baseline, backend comparison (generated CLDR subsets vs ICU4X), architectural selection, pinned CLDR 48.0 data manifest, offline regeneration workflow, and initial 6-locale support matrix for Trout's opt-in native locale provider (`std::i18n::native` + `std::i18n::native_data`).

## 1. Pre-Series Baseline & Architectural Decision

- **Pre-series baseline commit (`origin/main`):** `40ef824` (with portable `#292` foundation `#295`–`#300` integrated on `b67615a`).
- **Selected architecture:** **Generated CLDR 48.0 Subsets in Pure Trout (`std::i18n::native` + `TRLD1` immutable data bundles)** regenerated deterministically offline via [`ci/generate-cldr-data.py`](../../ci/generate-cldr-data.py).

### Measured Alternatives Comparison

| Criterion | Selected: Generated CLDR 48.0 Subset (Pure Trout `TRLD1`) | Alternative: ICU4X via Rust FFI (`trout-rt-abi`) |
| --- | --- | --- |
| External Rust crate dependencies added | **0** (`Cargo.lock` & `deny.toml` unchanged) | ~35–50 crates (`icu_*`, `zerovec`, `yoke`, `litemap`, `tinystr`, `fixed_decimal`, `serde`/`postcard`), risking `multiple-versions = "deny"` violations |
| New `unsafe` / `trout-rt-abi` C ABI surface | **0 lines** (`#![forbid(unsafe_code)]` preserved) | New C ABI shims + buffer-marshaling `unsafe` blocks in `trout-rt-abi` |
| `trout-kernel` impact | **0 lines, 0 deps** (2,520 lines < 5,000) | 0 lines (must stay isolated from kernel) |
| Retained locale data in no-use binaries | **0 bytes** (`--emit-ir` verifies zero `std__i18n__native` / `TRLD1` symbols) | Requires careful archive-member splitting in `libtrout_rt.a` |
| 1-locale (`en-US`, decimals only) bundle size | **141 bytes** (`41.3 ms` offline regeneration) | Tens of KB minimum runtime + baked data |
| 2-locale parent closure (`fr-CA` -> `fr-FR`, decimals + currency) | **538 bytes** (`38.9 ms` offline regeneration) | Larger per-locale overhead |
| 6-locale bundle (`en-US`, `fr-FR`, `tr-TR`, `ar-EG`, `pl-PL`, `ja-JP`; plurals + decimals + currency) | **1,569 bytes** (`43.8 ms` offline regeneration) | ~150–400 KB baked data + library code |
| Cross-target parity (Linux/macOS/Windows/Wasm32) | **Identical pure Trout across Cranelift, LLVM release, and freestanding Wasm** | Separate native FFI compilation per target + no freestanding Wasm without runtime |
| Ambient OS locale / runtime network access | **Zero** | Zero (if configured with baked/blob provider) |

**Decision rationale:** Pure-Trout generated CLDR subsets match Trout's proven Unicode table architecture (`ci/generate-unicode-tables.py` from `#114` and `#296`), introduce zero external dependencies, zero `unsafe` FFI code, and zero `libtrout_rt.a` bloat, achieve sub-2 KB payloads for all 6 initial locales, and execute identically on native and WebAssembly targets.

## 2. Initial 6-Locale Support Matrix

| Locale | Direction | Calendar | Numbering System | Grouping / Decimal | Min Grouping Digits | Plural Rule (Cardinal) | Default Currency (CLDR 48.0 Sample) | Case / Collation Profile (N05) |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `en-US` | `ltr` | `gregory` | `latn` (`0`–`9`) | `,` / `.` | `1` | `en` (`one`, `other`) | `USD` (`$1,234.50`) | `default` / `root` |
| `fr-FR` | `ltr` | `gregory` | `latn` (`0`–`9`) | `U+202F` (NNBSP) / `,` | `1` | `fr` (`one`, `other`) | `EUR` (`1\u202f234,50\u00a0€`) | `default` / `fr` |
| `tr-TR` | `ltr` | `gregory` | `latn` (`0`–`9`) | `.` / `,` | `1` | `tr` (`one`, `other`) | `TRY` (`₺1.234,50`) | `turkish` (`İ`/`ı`) / `tr` |
| `ar-EG` | `rtl` | `gregory` | `arab` (`٠`–`٩`) | `U+066C` / `U+066B` | `1` | `ar` (6 categories) | `EGP` (`\u200f١٬٢٣٤٫٥٠\u00a0ج.م.\u200f`) | `default` / `ar` |
| `pl-PL` | `ltr` | `gregory` | `latn` (`0`–`9`) | `U+00A0` (NBSP) / `,` | `2` (`1234,50` ungrouped; `12\u00a0345,50` grouped) | `pl` (`one`, `few`, `many`, `other`) | `PLN` (`1234,50\u00a0zł`) | `default` / `pl` |
| `ja-JP` | `ltr` | `gregory` | `latn` (`0`–`9`) | `,` / `.` | `1` | `ja` (`other`) | `JPY` (`￥1,235`, 0 fraction digits) | `default` / `ja` |

*(Additionally `fr-CA` -> `fr-FR` is included in `data/i18n/cldr-48-subset.json` to exercise automatic parent-dependency closure and currency symbol inheritance.)*

### Operation Rollout Across `#294`

- **N01 (`#301`, shipped here):** `TRLD1` v1.0 immutable bundle format, checksum/version/truncation validation, locale + parent-closure & feature subsetting, `NativeProvider` implementing `#295` `spec LocaleProvider`, disabled path, and core CLDR 48.0 decimal, currency, and cardinal plural execution.
- **N02 (`#302`, shipped here):** Zero-float exact decimal & currency formatter (`DecimalAmount` with explicit sign and bounded scale `[-32, 32]`, preserving large integers `> 2⁵³` and `i64::MIN..=i64::MAX`), all 5 `RoundingMode`s (`RoundHalfEven`, `RoundHalfExpand`, `RoundFloor`, `RoundCeil`, `RoundTrunc`), explicit `NegativeZeroPolicy`, CLDR `currencySpacing` NBSP, non-finite float rejection (`validate_finite_f64`), full CLDR 48.0 cardinal plural rules across all 6 locales, explicit display-rounding-to-plural APIs (`round_decimal_for_display`, `plural_operands_for_display`, `select_plural_for_display`), zero-allocation measure/write bounded buffer APIs (`measure_decimal`, `format_decimal_into`, `measure_currency`, `format_currency_into`), unchanged `#298` catalog interoperability across `StubProvider` and `NativeProvider`, and independent pinned fixtures (`crates/trout-cli/tests/fixtures/i18n/native-numbers-v1-vectors.json`).
- **N03 (`#303`, shipped here):** Independently pinned public-domain IANA tzdb (`2026e`) `TRTZ1` v1.0 transition index (`std::i18n::tz` + `std::i18n::tz_data` + `ci/generate-tzdb-data.py`), fixed-stride 12-byte packed hex transitions for zero-allocation $O(\log N)$ binary search, pre-parsed POSIX TZ future rules over explicit horizon `1900..=2100`, IANA `Link` alias resolution, gap/overlap/out-of-range classification, 5 explicit `Disambiguation` modes, lossless explicit-offset round-trips (`resolve_local_with_offset`), and zero changes to `std::time`.
- **N04 (`#304`, shipped here):** CLDR 48.0 Gregorian date/time formatting (`CAP_DATES` / `CAP_TIME_ZONES`) over N03 `std::i18n::tz` and N02 localized digits (`native_provider_with_tz`, `format_instant`, `format_instant_cached`, `format_zoned_date`, `measure_instant`, `format_instant_into`, `LocaleProvider::format_date`), surfacing `ResolvedDateOptions`, bounded caller-owned `DatePatternCache` (`<= 8` entries, zero mutable globals), explicit numeric offset fallbacks, fail-closed rejection of unsupported calendars/zones and un-disambiguated DST overlaps/gaps, and byte-for-byte parity with `#299`'s `host-intl-v1-vectors.json` under CLDR 48.0 / tzdb 2026e.
- **N05 (`#305`, shipped here):** Explicit locale-aware case conversion (`measure_lowercase_locale`, `to_lowercase_locale_into`, `to_lowercase_locale`, `measure_uppercase_locale`, `to_uppercase_locale_into`, `to_uppercase_locale`) and UTS #10 / CLDR 48.0 collation (`std::i18n::collation`, `LocaleProvider::compare_strings`, `measure_sort_key`, `write_sort_key_into`, `build_sort_key`, `compare_sort_keys`, `compare_strings_deterministic`, `compare_sort_keys_deterministic`, `equals_under_collation`) over `#296` `std::unicode::norm::nfd` (`CAP_CASE_MAPPING` / `CAP_COLLATION`), with versioned `SortKeyIdentity` enforcement and zero changes to `Str` equality, byte ordering, `HashMap` hashing, or locale-independent `std::unicode`.
- **N06 (`#306`, shipped here):** Cumulative host-vs-native parity against `#299` `host-intl-v1-vectors.json` and `#298` compiled catalogs, offline CLDR/tzdb refresh + sort-key invalidation + bit-for-bit SHA-256 rollback, bounded cache & zero-linkage CI gate ([`ci/check_i18n_native_qualification.py`](../../ci/check_i18n_native_qualification.py)), multi-locale/multi-zone showcase ([`examples/runnable/i18n_native_showcase.tr`](../../examples/runnable/i18n_native_showcase.tr)), and cumulative support matrix + footprint report ([`docs/design/i18n-native-support-matrix-v1.md`](i18n-native-support-matrix-v1.md)).

## 3. Data Provenance, License, and Offline Regeneration

- **Pinned CLDR release:** `48.0` (aligned with Unicode `17.0.0` and ICU `78.3`)
- **Pinned Unicode version:** `17.0.0`
- **Pinned IANA tzdb release (tracked independently from CLDR):** `2026e` (Public Domain, [`data/i18n/TZDB-LICENSE.txt`](../../data/i18n/TZDB-LICENSE.txt))
- **License:** `Unicode-3.0` ([`data/i18n/LICENSE.txt`](../../data/i18n/LICENSE.txt)) for CLDR; Public Domain for IANA tzdb
- **CLDR Source & Manifest:** [`data/i18n/cldr-48-subset.json`](../../data/i18n/cldr-48-subset.json) (`sha256: 82b7ea3bb6e0ae9c71c244311c1a26a42e6713aa78317e6ad60c87a98d247017`), [`data/i18n/cldr-48-manifest.json`](../../data/i18n/cldr-48-manifest.json)
- **Default 6-locale CLDR generated module (plurals + decimals + currency + dates + collation + casing, `feature_flags: 222`):** [`std/i18n/native_data.tr`](../../std/i18n/native_data.tr) (`7,613 bytes`, `sha256: 0eed5ea195e1e67485bbc925b1e7825a32c66422911b93cdffc9250a33e502ca`; minimal 1-locale decimals subset remains `141 bytes`)
- **IANA tzdb Source & Manifest:** [`data/i18n/tzdb-2026e-subset.json`](../../data/i18n/tzdb-2026e-subset.json) (`sha256: 6f621fb18a676d78ec538d27d0f21e239d7434252a6f5030ff0ef6522090010a`), [`data/i18n/tzdb-2026e-manifest.json`](../../data/i18n/tzdb-2026e-manifest.json)
- **Default 10-zone tzdb generated module:** [`std/i18n/tz_data.tr`](../../std/i18n/tz_data.tr) (`15,607 bytes`, `1,165 transitions`, `16 aliases`, `sha256: f20910047c723d817dc5aba1df8312826d4cdba9b0245b17858da9798ffe0479`)

Regenerate or verify offline without network access:

```sh
python3 ci/generate-cldr-data.py
python3 ci/generate-cldr-data.py --check
python3 ci/generate-tzdb-data.py
python3 ci/generate-tzdb-data.py --check
# Subset examples:
python3 ci/generate-cldr-data.py --locales en-US --features decimals --emit-bundle target/en_dec.trld
python3 ci/generate-tzdb-data.py --zones UTC,Asia/Kathmandu --emit-bundle target/min.trtz
```

## 4. Schema Versioning, Bounds, and Error Contract

- **Separation of immutable data and scratch storage:** `NativeBundle` holds only immutable `Str` slices into `.rodata` or caller-provided storage; every formatting call allocates exclusively in the caller's `StackPool` (`@p ! Alloc(p)`).
- **Zero-partial-state validation (`native::load_bundle`):**
  - Empty or truncated input -> `Err(provider::MissingData)`
  - Incompatible contract or `TRLD1` schema major version -> `Err(provider::IncompatibleContractVersion)`
  - Invalid magic, trailing bytes, checksum mismatch (`fnv1a64`), or malformed record -> `Err(provider::InvalidInput)`
  - Uncompiled feature requested via `native_provider_with_features` or called on a subset/disabled provider -> `Err(provider::UnsupportedFeature)`
  - Absent locale -> `Err(provider::UnsupportedLocale)`
- **No external resource capabilities granted implicitly:** Loading an external `.trld` file from disk uses ordinary root-approved Trout `FS` capabilities; using checked-in `std::i18n::native_data` requires zero ambient effects.
- **Size & startup budget:** Initial 6-locale `.rodata` payload is budgeted at `<= 64 KB` across N01–N05 (`7.61 KB` CLDR + `15.6 KB` 10-zone tzdb = `23.2 KB` used across N01–N05), with `0 bytes` retained in no-use binaries and `< 1 ms` cold bundle validation.

## 5. Stub-to-Native Swap & Verification

See [`examples/runnable/i18n_native_swap.tr`](../../examples/runnable/i18n_native_swap.tr) for an unchanged generic consumer (`fn format_price_summary[P: i18n::LocaleProvider]`) running across `StubProvider`, `DisabledProvider`, and `NativeProvider`, verified by [`crates/trout-cli/tests/std_i18n_native.rs`](../../crates/trout-cli/tests/std_i18n_native.rs).

## 6. Native Decimal, Currency, and Cardinal Plural Engine (`#302`)

### Exact Decimal & Currency Policy

- **Zero binary float conversion:** `DecimalAmount` digits, explicit sign, and bounded base-10 scale (`exponent` in `[-32, 32]`) are indexed virtually in base 10 with zero `f64` conversion and zero intermediate heap allocation, preserving integers above `2⁵³` (`9007199254740993`, `i64::MIN`, `i64::MAX`) and full carry propagation (`999.995 -> 1,000.00`).
- **Bounds & option errors:** `min_fraction_digits <= max_fraction_digits <= 18` (`MAX_FRACTION_DIGITS = 18`) and `min_integer_digits <= 64` (`MAX_INTEGER_PADDING = 64`), returning `Err(provider::InvalidInput)` on violations; out-of-range scales or non-digit decimals return `Err(provider::InvalidDecimal)`; non-finite floats (`NaN`, `±Infinity`) are rejected deterministically by `validate_finite_f64` with `Err(provider::InvalidDecimal)`.
- **Rounding & negative zero:** Implements all 5 `RoundingMode`s (`RoundHalfEven`, `RoundHalfExpand`, `RoundFloor`, `RoundCeil`, `RoundTrunc`). Default `NegativeZeroPolicy::NegZeroPreserveSign` matches CLDR/ICU (`-0.001` rounded to 2 dp -> `"-0.00"`); `NegativeZeroPolicy::NegZeroNormalizeToZero` or `SignDisplay::SignExceptZero` normalizes signed zero to `"0.00"`.
- **Currency formatting & precision:** Currency fraction digits come strictly from the bundle (`JPY` -> `0`, `USD`/`EUR`/`TRY`/`EGP`/`PLN` -> `2`, `BHD` -> `3`). Unknown currency codes return `Err(provider::MissingData)`, invalid ISO 4217 codes return `Err(provider::InvalidCurrencyCode)`, and unsupported `CurrencyDisplay::CurrencyName` returns `Err(provider::UnsupportedFeature)`. Prefix alphabetic ISO codes (`CurrencyCode` or code fallback such as `BHD`) insert CLDR `currencySpacing` NBSP (`U+00A0`).
- **`std::fmt` preservation:** `std::fmt` remains strictly locale-independent ASCII for machine/wire serialization.

### Display Rounding & CLDR Cardinal Plurals

- Direct `select_plural` evaluates CLDR 48.0 cardinal rules on exact caller `PluralOperands` (`en`: `i=1 && v=0`; `fr`: `i=0 || i=1`; `tr`: `i=1 && w=0`; `pl`: `v=0` with `one`/`few`/`many`; `ar`: `w=0` across all 6 categories `zero`/`one`/`two`/`few`/`many`/`other`; `ja`: `other`), distinguishing `1` vs `1.0` per locale.
- When plural selection must track a rounded display string (UTS #35 Part 3 §5.1.1, e.g., `0.996` formatted at 0 dp -> `"1"` (`one`) vs 2 dp -> `"1.00"` (`other`)), call `round_decimal_for_display`, `plural_operands_for_display`, or `select_plural_for_display`.

### Bounded Measure / Write Buffer Contract

- `measure_decimal` / `measure_decimal_with_policy` and `measure_currency` compute exact UTF-8 byte lengths with zero allocation.
- `format_decimal_into` / `format_decimal_into_with_policy` and `format_currency_into` / `format_currency_into_with_policy` write directly into caller-owned `Bytes`:
  - `needed <= dst.len` (including exact-fit `needed == dst.len`) writes `needed` bytes and returns `Ok(needed)` without touching trailing bytes.
  - `needed > dst.len` fails closed with `Err(provider::BufferTooSmall)` leaving `dst` 100% unmodified.
- Verified against independent pinned fixtures in [`crates/trout-cli/tests/fixtures/i18n/native-numbers-v1-vectors.json`](../../crates/trout-cli/tests/fixtures/i18n/native-numbers-v1-vectors.json) and [`crates/trout-cli/tests/std_i18n_native_numbers.rs`](../../crates/trout-cli/tests/std_i18n_native_numbers.rs) (including unchanged `#298` catalog execution across `StubProvider` and `NativeProvider`, Cranelift, LLVM release, host `LC_ALL`/`TZ` overrides, and Node ICU 78.3 cross-checks).

## 7. Opt-In IANA Time-Zone Provider (`std::i18n::tz`, `#303`)

- **Separate tzdb release pinning:** IANA tzdb `2026e` is pinned independently from CLDR `48.0` in [`data/i18n/tzdb-2026e-subset.json`](../../data/i18n/tzdb-2026e-subset.json) and compiled offline by [`ci/generate-tzdb-data.py`](../../ci/generate-tzdb-data.py) into `TRTZ1` v1.0 immutable bundles (`std/i18n/tz_data.tr`). Unused zones and their aliases are completely omitted when generating minimal subsets (`--zones`).
- **Packed index & future rules:** Each zone packs sorted transitions into fixed 12-byte ASCII hex entries (10-char biased 40-bit timestamp + 2-char type index) for zero-allocation $O(\log N)$ binary search, paired with pre-parsed POSIX TZ `Mm.w.d[/s]` future rules (supporting Northern & Southern Hemispheres, half-hour DST shifts, `/24` midnight end-of-day transitions, and non-hour offsets) over the explicit horizon `1900..=2100`.
- **No implicit guessing:**
  - `resolve_instant(prov, zone, instant)` maps `std::time::SystemTime` to `ZonedInstant` preserving nanosecond precision (`nanos`), returning `Err(TzOutOfRange)` outside `[min_epoch_secs, max_epoch_secs]`.
  - `resolve_local(prov, zone, local)` returns `LocalUnique(z)`, `LocalAmbiguous(earlier, later)` (guaranteed `earlier.instant.secs < later.instant.secs`), `LocalNonexistent(LocalGap)`, or `LocalOutOfRange`.
  - `disambiguate_local(prov, zone, local, policy)` requires an explicit `Disambiguation` (`DisambiguateReject`, `DisambiguateCompatible`, `DisambiguateEarlier`, `DisambiguateLater`, `DisambiguateNextValid`).
  - `resolve_local_with_offset(prov, zone, local, expected_offset_secs)` guarantees lossless round-trips for every valid instant including fall-back overlaps (`Err(TzOffsetMismatch)` on wrong offset).
  - `to_datetime(zi)` produces a `std::time::DateTime` interoperable with `std::time::format_rfc3339` and `std::time::to_unix` while keeping `std::time` completely independent of time-zone data.
- **Verification:** Cross-checked immediately before (`t-1`), at (`t`), and after (`t+1`) 15 selected transitions across `UTC`, `America/Los_Angeles`, `Europe/Paris`, `Asia/Kathmandu`, `Australia/Lord_Howe`, `Asia/Tokyo`, and `Africa/Cairo` (including 1948/1951/1986 historical transitions and 2050 POSIX future transitions) in [`tzdb-2026e-v1-vectors.json`](../../crates/trout-cli/tests/fixtures/i18n/tzdb-2026e-v1-vectors.json) and [`std_i18n_tz.rs`](../../crates/trout-cli/tests/std_i18n_tz.rs) across Cranelift (under conflicting `TZ`), LLVM release, and freestanding `wasm32-unknown-unknown`.

## 8. Localized Gregorian Date & Time Formatting (`#304`)

### Supported Options & Resolved Settings

- **Activation:** Attach an N03 `tz::TzProvider` via `native::native_provider_with_tz(cldr_bundle, tz_prov)` (enabling `CAP_DATES | CAP_TIME_ZONES`). Calling date formatting on `native_provider(cldr_bundle)` without a time-zone provider fails closed with `Err(provider::UnsupportedFeature)`.
- **Supported styles & overrides:**
  - `DateStyle`: `DateStyleNone`, `DateStyleFull`, `DateStyleLong`, `DateStyleMedium`, `DateStyleShort`
  - `TimeStyle`: `TimeStyleNone`, `TimeStyleFull`, `TimeStyleLong`, `TimeStyleMedium`, `TimeStyleShort` (at least one of date/time style must be non-none, else `Err(InvalidInput)`)
  - `HourCycle`: `HourCycleDefault` (locale-driven: `h12` for `en-US`/`ar-EG`, `h23` for `fr-FR`/`tr-TR`/`pl-PL`/`ja-JP`), plus explicit `HourCycleH11`, `HourCycleH12`, `HourCycleH23`, `HourCycleH24`
  - `TimeZoneNameStyle`: `TzNameNone`, `TzNameShort`, `TzNameLong`, `TzNameShortOffset`, `TzNameLongOffset` (when `TzNameNone`, `TimeStyleLong` implies `TzNameShort` and `TimeStyleFull` implies `TzNameLong`; zones without localized short/long display names fall back deterministically to explicit localized numeric offsets such as `GMT+5:45`, `UTC+2`, or `غرينتش+٣`)
  - **Calendar scope:** Strictly Gregorian (`"gregory"`, including Japanese localized Gregorian dates such as `2026年3月8日日曜日` and `2026/07/15 9:00:00 JST`). Non-Gregorian calendars (`"japanese"`, `"islamic"`, `"hebrew"`, `"iso8601"`, etc.) fail closed with `Err(provider::UnsupportedFeature)`.
- **Resolved settings & bounded cache:** `format_instant`, `format_instant_cached`, and `format_zoned_date` return `FormattedDateResult { text, resolved: ResolvedDateOptions }` surfacing effective `locale`, `calendar`, `numbering_system`, `time_zone`, `canonical_time_zone`, `hour_cycle`, styles, `offset_secs`, `is_dst`, and `zone_abbr`. `date_pattern_cache(capacity)` (`1 <= capacity <= 8`) provides caller-owned bounded FIFO caching with zero mutable globals so concurrent callers never interfere.
- **Overlap & invalid local time handling:** `format_zoned_date` / `LocaleProvider::format_date` verifies explicit `offset_secs` via `tz::resolve_local_with_offset` when `has_offset == true` (keeping fall-back overlap instants distinguishable, e.g., `Nov 1, 2026, 1:30:00 AM EDT` vs `EST`), and rejects un-disambiguated overlaps or spring-forward gaps with `Err(provider::InvalidDate)` when `has_offset == false`. Machine-readable `std::time::format_rfc3339` remains unchanged.

### Host Parity & Data-Version Provenance (`#299` vs `#304`)

- Under matching data releases (**CLDR `48.0` / ICU `78.3` + IANA tzdb `2026e`**) and equivalent options (`DateStyleMedium`, `TimeStyleLong`), `NativeProvider` matches `#299`'s [`host-intl-v1-vectors.json`](../../crates/trout-cli/tests/fixtures/i18n/host-intl-v1-vectors.json) (`page_cases` and `dst_boundary_cases`) and `web/trout-i18n-intl.mjs::formatDate` **byte-for-byte** across `en-US`, `fr-FR`, `ja-JP`, `ar-EG`, and `pl-PL`.
- **Reviewed option / version differences:**
  1. Compiled `#298` catalogs (`std::i18n::catalog`) call `LocaleProvider::format_date` with `provider::default_date_options()` (`DateStyleMedium` + `TimeStyleShort` + `TzNameShort`, omitting seconds, e.g. `Mar 8, 2026, 3:30 AM EDT`), whereas `#299`'s JS adapter default uses `{ dateStyle: "medium", timeStyle: "long" }` (including seconds, e.g. `Mar 8, 2026, 3:30:00 AM EDT`) because ECMA-402 forbids combining `dateStyle`/`timeStyle` with `timeZoneName`.
  2. When comparing against a host browser/Node runtime built on a different CLDR or tzdb release than Trout's pinned `48.0` / `2026e`, exact byte equality is not assumed; callers compare against the pinned provenance versions recorded in `cldr-48-manifest.json`, `tzdb-2026e-manifest.json`, and `ResolvedDateOptions`.
- **Examples & verification:** See [`examples/runnable/i18n_native_dates.tr`](../../examples/runnable/i18n_native_dates.tr), [`native-dates-v1-vectors.json`](../../crates/trout-cli/tests/fixtures/i18n/native-dates-v1-vectors.json), and [`std_i18n_native_dates.rs`](../../crates/trout-cli/tests/std_i18n_native_dates.rs).

## 9. Explicit Locale-Aware Case Conversion & Unicode/CLDR 48.0 Collation (`#305`)

### Locale-Aware Case Conversion (`CAP_CASE_MAPPING`)

- **Explicit opt-in APIs:** `native::{measure_lowercase_locale, to_lowercase_locale_into, to_lowercase_locale, measure_uppercase_locale, to_uppercase_locale_into, to_uppercase_locale}` operate strictly in bounded caller storage (`MAX_CASE_INPUT_BYTES = 16384`; exact-fit `*_into` succeeds, while `needed > dst.len` returns `Err(provider::BufferTooSmall)` leaving `dst` 100% untouched).
- **Implemented rules (Unicode 17.0.0 SpecialCasing):**
  - **Turkish (`tr-TR`, `case_profile: "turkish"`):** `i` (`U+0069`) -> `İ` (`U+0130`), `ı` (`U+0131`) -> `I` (`U+0049`), `İ` (`U+0130`) -> `i`, `I` (`U+0049`) followed by `U+0307` (`After_I` / `More_Above`, skipping marks with `ccc != 0 && ccc != 230`) -> `i` (consuming `U+0307`), otherwise `I` -> `ı`.
  - **Contextual Greek `Final_Sigma`:** `Σ` (`U+03A3`) preceded by a cased scalar (ignoring case-ignorable marks/punctuation) and not followed by a cased scalar lowercases to `ς` (`U+03C2`); standalone or word-initial/medial `Σ` lowercases to `σ` (`U+03C3`).
  - **Multi-scalar expansions:** Preserves all Unicode 17.0.0 unconditional expansions via `std::unicode::{lower_char, upper_char}` (e.g. `ß -> SS`, `ﬁ -> FI`, non-Turkish `İ -> i\u{0307}`).
- **General text independence:** Default `std::unicode::{to_lowercase, to_uppercase, eq_fold}` remains strictly locale-independent and never imports `std::i18n::collation` or `std::i18n::native`.

### UTS #10 / CLDR 48.0 Collation Subset (`CAP_COLLATION`)

- **Canonical equivalence via `#296` NFD:** Every collation input (`MAX_COLLATION_INPUT_BYTES = 1024`) is normalized to NFD via `std::unicode::norm::nfd` with a zero-copy fast path when `norm::quick_check(norm::Nfd, s)` returns `norm::QcYes`. Precomposed vs decomposed sequences (`café` vs `cafe\u{0301}`, `İ` vs `I\u{0307}`) and canonically reordered combining marks (`a\u{0323}\u{0302}` vs `a\u{0302}\u{0323}`) produce identical collation weights and identical sort keys across all 5 strengths (`StrengthPrimary` through `StrengthIdentical`).
- **Implemented CLDR 48.0 tailoring profiles:**
  - `root` / `fr` (`en-US`, `fr-FR`): Latin A–Z primary order, DUCET-aligned combining-mark secondary weights, German `ß` expansion (`ss == ß` at `StrengthPrimary`; `ss == SS < ß` at `StrengthSecondary`; `ss < sS < Ss < SS < ß` at `StrengthTertiary`), forward secondary accents (`coté < côte`).
  - `fr-CA`: Backward secondary accent ordering (`cote < côte < coté < côté`).
  - `tr` (`tr-TR`): Primary tailorings `c < ç < d`, `g < ğ < h`, `ı < I < i < İ` (`ı == I < i == İ` at primary), `o < ö < p`, `s < ş < t`, `u < ü < v`.
  - `pl` (`pl-PL`): Primary tailorings `a < ą < b`, `c < ć < d`, `e < ę < f`, `l < ł < m`, `n < ń < o`, `o < ó < p`, `s < ś < t`, `z < ź < ż`.
  - `ar` (`ar-EG`): Standard 28-letter Arabic alphabetical primary order (`أ`..`ي`) with hamza/diacritic secondary weights.
  - `ja` (`ja-JP`): Hiragana/Katakana base kana order with combining dakuten (`U+3099`) and handakuten (`U+309A`) at secondary level (`か == が` at primary, `か < が` at secondary/tertiary).
- **Options & fail-closed fallback:**
  - Supports all 5 `CollationStrength` levels (`StrengthPrimary`..`StrengthIdentical`), `numeric: bool` (integer-run comparison so `file2 == file02 < file10`), `case_first` (`CaseFirstDefault`/`CaseFirstUpper`/`CaseFirstLower`/`CaseFirstOff`), and `AlternateShifted` / `ignore_punctuation: bool` (punctuation ignored through tertiary, retained at quaternary).
  - `collation_type` accepts `""`, `"default"`, `"standard"`, and `"search"`; unsupported `-u-co-` tailorings (e.g. `"phonebk"`, `"pinyin"`, `"stroke"`, `"emoji"`) fail closed with `Err(provider::UnsupportedFeature)` instead of silently downgrading. Unsupported locales fail closed with `Err(provider::UnsupportedLocale)` with zero fallback to host `LC_ALL`/`LANG`.
- **Direct vs Sort-Key Consistency & Key Identity:**
  - Direct comparison (`LocaleProvider::compare_strings`) and bounded sort keys (`measure_sort_key`, `write_sort_key_into`, `build_sort_key`, `collation::compare_sort_keys`) serialize the exact same multi-level big-endian weight stream (`L1` / `0x0000` / `L2` / `0x0000` / `L3` / `0x0000` / `L4` / `0x0000` / `L5 NFD`), guaranteeing exact direct-vs-key agreement, reflexivity, symmetry of equality, antisymmetry, and transitivity.
  - Every `collation::SortKey` embeds a `SortKeyIdentity` containing `contract`, `cldr_version`, `unicode_version`, `locale`, `collation_profile`, all `CollationOptions`, and a deterministic 64-bit FNV-1a `fingerprint`. Comparing keys produced with different locales, options, or data versions fails closed with `Err(provider::IncompatibleContractVersion)` (requiring key regeneration); empty/malformed identities return `Err(provider::InvalidInput)`.
- **Equality & Deterministic Tie-Breaking:**
  - `native::equals_under_collation` reports exact locale collation equivalence (`compare_strings == Equal`), preserving distinctions like `cafe == café` under `StrengthPrimary` or `file02 == file2` under `numeric: true`.
  - When a total, reproducible sort order is required over collation-equal strings without altering `equals_under_collation`, `native::compare_strings_deterministic` and `collation::compare_sort_keys_deterministic` break `slice::Equal` ties deterministically using raw UTF-8 byte order on the caller's original strings.
- **Explicit Subset Limitations:**
  - Designed for the 6-locale + `fr-CA` native subset within Trout's `<= 64 KB` `.rodata` budget; full 100,000-entry DUCET tables, Han radical/stroke/pinyin CJK tailorings, Lithuanian/Dutch/Azerbaijani SpecialCasing, and locale-specific `-u-co-` search/phonebook tailorings are intentionally excluded and fail closed rather than approximating.
  - Ordinary `Str` equality (`==`), `std::slice::Ord` byte ordering, `HashMap`/`Hash` identity, and `std::unicode` case folding remain 100% unchanged and retain zero collation or CLDR payload in binaries that do not import `std::i18n::native` or `std::i18n::collation`.
- **Verification:** See [`native-collation-v1-vectors.json`](../../crates/trout-cli/tests/fixtures/i18n/native-collation-v1-vectors.json) and [`std_i18n_native_collation.rs`](../../crates/trout-cli/tests/std_i18n_native_collation.rs).




