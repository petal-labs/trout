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
- **N02 (`#302`):** Full rounding modes, negative zero / sign display / explicit scale & measure/write bounded buffers, and catalog integration across stub and native providers.
- **N03 (`#303`):** Independently pinned IANA tzdb (`2026e`) transition index, gap/overlap disambiguation, and alias resolution.
- **N04 (`#304`):** Localized Gregorian date/time formatting (`CAP_DATES` / `CAP_TIME_ZONES`).
- **N05 (`#305`):** Locale-aware casing (Turkish dotted/dotless I) and Unicode/CLDR collation (`CAP_CASE_MAPPING` / `CAP_COLLATION`).
- **N06 (`#306`):** Cross-platform qualification, offline data update/rollback, and host parity matrix.

## 3. Data Provenance, License, and Offline Regeneration

- **Pinned CLDR release:** `48.0` (aligned with Unicode `17.0.0` and ICU `78.3`)
- **Pinned Unicode version:** `17.0.0`
- **Pinned IANA tzdb release (tracked independently for N03 `#303`):** `2026e`
- **License:** `Unicode-3.0` ([`data/i18n/LICENSE.txt`](../../data/i18n/LICENSE.txt))
- **Source & Manifest:** [`data/i18n/cldr-48-subset.json`](../../data/i18n/cldr-48-subset.json) (`sha256: 768c00586e44e50f04b3e76dda6995c0dd1918b91430141c3a3d254aaaa19202`), [`data/i18n/cldr-48-manifest.json`](../../data/i18n/cldr-48-manifest.json)
- **Default 6-locale generated module:** [`std/i18n/native_data.tr`](../../std/i18n/native_data.tr) (`1,569 bytes`, `sha256: 63776170f23166c20843a83825bb4d29030accdadaf10dea55e30a585846ffcb`)

Regenerate or verify offline without network access:

```sh
python3 ci/generate-cldr-data.py
python3 ci/generate-cldr-data.py --check
# Subset example (only en-US decimals, 141 bytes):
python3 ci/generate-cldr-data.py --locales en-US --features decimals --emit-bundle target/en_dec.trld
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
- **Size & startup budget:** Initial 6-locale `.rodata` payload is budgeted at `<= 64 KB` across N01–N05 (`1.57 KB` used in N01), with `0 bytes` retained in no-use binaries and `< 1 ms` cold bundle validation.

## 5. Stub-to-Native Swap & Verification

See [`examples/runnable/i18n_native_swap.tr`](../../examples/runnable/i18n_native_swap.tr) for an unchanged generic consumer (`fn format_price_summary[P: i18n::LocaleProvider]`) running across `StubProvider`, `DisabledProvider`, and `NativeProvider`, verified by [`crates/trout-cli/tests/std_i18n_native.rs`](../../crates/trout-cli/tests/std_i18n_native.rs).
