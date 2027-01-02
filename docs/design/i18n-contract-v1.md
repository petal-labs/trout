# Portable Internationalization Contract (`trout.i18n.contract.v1`)

This document publishes the versioned locale context, BCP 47 tag parser, RFC 4647 lookup rules, and shared `LocaleProvider` contract introduced in [#295](https://github.com/petal-labs/trout/issues/295) for both [#292](https://github.com/petal-labs/trout/issues/292) (portable & host-backed i18n) and [#294](https://github.com/petal-labs/trout/issues/294) (opt-in native locale services).

- **Schema ID:** `trout.i18n.contract.v1` (`std::i18n::contract_schema_id()`)
- **Contract version:** `1.0` (`CONTRACT_MAJOR = 1`, `CONTRACT_MINOR = 0`)
- **Pinned IANA Language Subtag Registry provenance:** `2025-08-25` (`std::i18n::iana_registry_date()`)
- **Pre-series baseline commit for #292:** `db92654` (`Report build errors from check, fix async dyn in tasks, keep comments in fmt (#423)`)
- **Shared machine-readable fixtures:** [`crates/trout-cli/tests/fixtures/i18n/contract-v1-vectors.json`](../../crates/trout-cli/tests/fixtures/i18n/contract-v1-vectors.json)
- **Runnable offline example (native & Wasm):** [`examples/runnable/i18n_contract.tr`](../../examples/runnable/i18n_contract.tr)

---

## 1. Module Layout and Dependency Boundary

`std::i18n` is implemented in pure Trout with zero ambient effects (`! IO`, `! Net`, `! FS`, `! Env`, `! Clock`), zero host calls, zero locale databases, and zero dependency on `std::unicode` or `std::fmt`:

| Module | Responsibility |
| --- | --- |
| `std::i18n::tag` | Bounded BCP 47 (RFC 5646) parser, syntactic canonicalizer, and pinned IANA alias resolver |
| `std::i18n::lookup` | RFC 4647 §3.4 lookup, policy handling, writing direction, catalog inheritance separation, and `LocaleContext` |
| `std::i18n::provider` | Versioned typed inputs (`DecimalAmount`, `CurrencyAmount`, `PluralOperands`, `ZonedDateInput`, `CollationOptions`, `MessageRequest`/`MessageArg`), `I18nError`, `ProviderCapabilities`, and `spec LocaleProvider` |
| `std::i18n::stub` | Deterministic offline `StubProvider` and `DisabledProvider` for native and Wasm testing |
| `std::i18n` | Public facade re-exporting all public types, constants, and functions |

Programs that do not import `std::i18n` retain zero i18n code or data.

---

## 2. Bounded BCP 47 Language Tags (`std::i18n::tag`)

### 2.1 Capacity Bounds

Every parse validates explicit bounds (`ParseLimits`) before allocating:

| Constant | Default | Meaning |
| --- | --- | --- |
| `MAX_TAG_BYTES` | `128` | Maximum tag length in ASCII bytes |
| `MAX_SUBTAGS` | `32` | Maximum hyphen-separated subtags |
| `MAX_EXTLANGS` | `3` | Maximum RFC 5646 extended language subtags (`2*3ALPHA` only) |
| `MAX_VARIANTS` | `8` | Maximum unique variant subtags |
| `MAX_EXTENSIONS` | `8` | Maximum unique singleton extension sequences |
| `MAX_EXTENSION_KEYS` | `16` | Maximum `-u-` attributes/keywords, `-t-` fields, or general extension subtags |
| `MAX_PRIVATE_USE` | `16` | Maximum private-use subtags after `-x-` |

Inputs exceeding any limit return `Err(TagError::CapacityExceeded)`.

### 2.2 Syntactic Validity, Canonical Case, and Singleton Handling

`parse_tag` / `parse_tag_with_limits` parses RFC 5646 §2.1 without pool allocation (`LocaleTag` borrows spans from `input`):

- **Allowed characters:** ASCII `[A-Za-z0-9-]`. Non-ASCII bytes, spaces, underscores, and punctuation return `Err(TagError::InvalidCharacter)`.
- **Subtag shape:** Every subtag is `1..=8` bytes; leading/trailing/empty subtags return `Err(TagError::InvalidSubtag)`.
- **Grandfathered forms:** All 17 irregular (`en-GB-oed`, `i-ami`, `i-bnn`, `i-default`, `i-enochian`, `i-hak`, `i-klingon`, `i-lux`, `i-mingo`, `i-navajo`, `i-pwn`, `i-tao`, `i-tay`, `i-tsu`, `sgn-BE-FR`, `sgn-BE-NL`, `sgn-CH-DE`) and 9 regular (`art-lojban`, `cel-gaulish`, `no-bok`, `no-nyn`, `zh-guoyu`, `zh-hakka`, `zh-min`, `zh-min-nan`, `zh-xiang`) RFC 5646 §2.1 tags are recognized with distinct `TagForm` variants (`GrandfatheredIrregular` / `GrandfatheredRegular`).
- **Singletons & extensions:**
  - Every non-`x` singleton (`[0-9a-wyz]`) requires at least one `2*8alphanum` subtag; trailing or adjacent singletons (`en-u`, `en-x`, `x`, `en-u-a-bb`) return `Err(TagError::DanglingSingleton)`.
  - Duplicate variants (case-insensitive) return `Err(TagError::DuplicateVariant)`.
  - Duplicate extension singletons (case-insensitive) return `Err(TagError::DuplicateSingleton)`.
  - Duplicate `-u-` attributes, duplicate `-u-` 2-character keywords (RFC 6067 / UTS #35 §3.6.1, `alphanum alpha`), and duplicate `-t-` field keys (RFC 6497 / UTS #35 §3.7, `alpha digit`) return `Err(TagError::DuplicateExtensionKey)`.
- **Canonical case & order (`format_syntactic`):**
  - Primary language and extlangs: `lowercase` (`zh`, `sr`)
  - Script: `TitleCase` (`Hant`, `Latn`, `Arab`)
  - Region: `UPPERCASE` (`US`, `TW`, or 3-digit UN M.49 `419`)
  - Variants, extensions, and private-use: `lowercase`
  - Extensions are ordered in ascending US-ASCII singleton order (`0`–`9`, `a`–`z`); `-u-` attributes and keywords and `-t-` fields are ordered ascending by lowercase ASCII key.

### 2.3 Syntactic Validity vs Registry Aliases vs Actual Support

These three concepts are kept strictly distinct:

1. **Syntactic validity (`parse_tag`):** Pure RFC 5646 grammar + duplicate/bound checks (`xx-Zzzz-ZZ` is syntactically valid even though no provider supports it).
2. **Pinned IANA registry aliases (`canonicalize`):** Returns both `syntactic` (original subtags in canonical case/order) and `canonical` (preferred-value replacements from the pinned `2025-08-25` IANA Language Subtag Registry, e.g. `iw-IL` → `he-IL`, `en-GB-oed` → `en-GB-oxendict`, `zh-cmn-Hans-CN` → `cmn-Hans-CN`, `no-bok` → `nb`, `i-klingon` → `tlh`, `de-DD` → `de-DE`, `ja-Latn-heploc` → `ja-Latn-alalc97`), along with `AliasStatus` (`Canonical`, `Aliased`, `DeprecatedNoReplacement`, `PrivateUseOnly`). Deprecated subtags without a single IANA replacement (`i-enochian`, `zh-min`, `sh`, `YU`, `SU`) are reported as `DeprecatedNoReplacement` without inventing an arbitrary target.
3. **Actual support (`lookup_locale` / `LocaleProvider`):** Determined exclusively by matching against an explicit caller-supplied `supported: Slice[Str]` set and/or an attached `LocaleProvider`.

---

## 3. RFC 4647 Lookup and Catalog Inheritance (`std::i18n::lookup`)

### 3.1 Lookup Truncation Without Dangling Singletons

`truncate_tag_once(tag)` implements RFC 4647 §3.4 right-to-left subtag truncation:

- Removes the rightmost hyphen-delimited subtag.
- Immediately removes any newly exposed trailing single-character singleton (`-u`, `-t`, `-x`, `-a`, or bare `x`) in a loop so no truncation step can ever leave a dangling singleton (`!has_dangling_singleton(next)`).
- Example: `en-US-u-nu-latn` → `en-US-u-nu` → `en-US` → `en` → `None`.
- Example: `x-private-1` → `x-private` → `None` (never `"x"`).

### 3.2 Tag Truncation vs Catalog Inheritance

RFC 4647 lookup truncation is **distinct** from CLDR-style catalog inheritance:

- **Lookup (`lookup_locale`):** Follows RFC 4647 §3.4 truncation (`zh-Hant-TW` → `zh-Hant` → `zh`) against the caller's explicit supported set and reports `FallbackTagTruncation` with `truncation_steps`.
- **Catalog inheritance (`catalog_parent`):** Strips extensions first and stops at CLDR script boundaries (`InheritanceScriptBoundary`) so `zh-Hant` does not inherit from `zh` (Simplified Chinese) and `sr-Latn` does not inherit from `sr` (Cyrillic Serbian).

### 3.3 Explicit Policies and Request-Scoped `LocaleContext`

`LookupConfig` requires callers to choose policies explicitly:

- `UnsupportedLocalePolicy`: `LocaleUseDefault` (falls back to explicit `default_locale` with `FallbackDefault`) or `LocaleReject` (returns `Err(I18nError::UnsupportedLocale)`).
- `ExtensionPolicy`: `ExtensionsStripUnsupported` (`ExtStripped`), `ExtensionsPreserveRequested` (`ExtPreservedUnverified`), or `ExtensionsRejectUnsupported` (returns `Err(I18nError::UnsupportedExtension)`).
- `AliasPolicy`: `AliasesApplyRegistry` (reports `FallbackAliasMatch` when an alias enabled a match) or `AliasesSyntacticOnly`.

`LocaleContext` carries:

- `contract`: `ContractVersion`
- `requested`, `resolved`: canonicalized tags allocated in the caller's pool
- `alias_status`, `fallback_reason`, `truncation_steps`
- `applied_locale_policy`, `applied_extension_policy`, `extension_outcome`
- `direction`: deterministic `DirLtr` / `DirRtl` (explicit script overrides language default, e.g. `ar-EG` → `DirRtl`, `ar-Latn` → `DirLtr`)
- `time_zone`: validated explicit IANA zone identifier (`validate_time_zone`, bounded to `MAX_TIME_ZONE_BYTES = 64`, rejecting path traversal and host defaults)
- `calendar`, `numbering_system`: resolved or preserved `-u-ca-` / `-u-nu-` metadata
- `capabilities`: `ProviderCapabilities`

Because `LocaleContext` and `LocaleProvider` hold no mutable global or ambient OS state, concurrent requests inside `async scope` resolve independent locales, directions, and time zones safely.

---

## 4. Versioned Provider Contract, Lifetimes, and Disabled Features (`std::i18n::provider`, `std::i18n::stub`)

### 4.1 Versioned Typed Inputs

| Domain | Types | Invariants |
| --- | --- | --- |
| Contract | `ContractVersion`, `ProviderCapabilities`, `ProviderKind` | `is_contract_compatible(req, actual)` requires matching `major` and `actual.minor >= req.minor`. Mismatches return `Err(IncompatibleContractVersion)`. |
| Plurals | `PluralRuleType`, `PluralCategory`, `PluralOperands` | Exact CLDR UTS #35 operands (`i_val`, `i_mod_100`, `v`, `w`, `f`, `t`, `c`, plus original digit strings) preserving integers > 2⁵³ and visible trailing zeros (`"1.0"` has `v = 1`, `w = 0`). |
| Decimals & Currency | `DecimalAmount`, `DecimalFormatOptions`, `CurrencyAmount`, `CurrencyFormatOptions` | Exact base-10 digit strings (`MAX_DECIMAL_DIGITS = 64`), no IEEE-754 drift, validated 3-letter uppercase ISO 4217 codes (`InvalidCurrencyCode`). |
| Zoned Dates | `ZonedDateInput`, `DateFormatOptions` | Extends `std::time::{Date, TimeOfDay, DateTime}` with validated explicit `time_zone` and optional `calendar`; never reads ambient OS time zone. |
| Collation | `CollationOptions`, `CollationStrength`, `CaseFirst`, `AlternateHandling` | Returns `std::slice::Ordering` for direct use with `std::slice` sorting/searching. |
| Messages | `MessageRequest`, `MessageArg`, `MessageValue` | Typed placeholder values (`MsgText`, `MsgInt`, `MsgDecimal`, `MsgCurrency`, `MsgZonedDate`) keep user strings as plain data, never markup or instructions. |

### 4.2 Caller-Owned Storage Lifetimes

- Every non-allocating method (`contract_version`, `capabilities`, `select_plural`, `compare_strings`) is pure with zero effects.
- Every allocating method (`format_decimal`, `format_currency`, `format_date`, `select_message`, `canonicalize`, `lookup_locale*`) takes `mut p: @stack` and returns `Result[T, I18nError] @p ! Alloc(p)`.
- Returned `Str` values live strictly in the caller's `StackPool`. Insufficient pool capacity returns `Err(I18nError::PoolExhausted)` (or `Err(TagError::TagPoolFull)` in `std::i18n::tag`) without partial state.
- `LocaleProvider` methods take immutable `self`, permitting shared immutable provider instances across concurrent tasks and request handlers.

### 4.3 Error Contract and Disabled-Feature Behavior

| Condition | Error |
| --- | --- |
| Malformed BCP 47 syntax, duplicate variant/singleton/key, or capacity exceeded | `I18nError::MalformedTag(TagError)` |
| Invalid or overlong IANA time zone identifier | `I18nError::InvalidTimeZone` |
| Malformed decimal string or scale > 18 | `I18nError::InvalidDecimal` |
| Non-ISO-4217 currency code | `I18nError::InvalidCurrencyCode` |
| Invalid calendar date or time-of-day field | `I18nError::InvalidDate` |
| Locale absent from supported set under `LocaleReject` or restricted provider | `I18nError::UnsupportedLocale` |
| Requested extension unsupported under `ExtensionsRejectUnsupported` | `I18nError::UnsupportedExtension` |
| Capability bit disabled (or `DisabledProvider`) | `I18nError::UnsupportedFeature` |
| Missing catalog or message entry | `I18nError::MissingData` |
| Incompatible `ContractVersion` between caller and provider | `I18nError::IncompatibleContractVersion` |
| Caller `StackPool` exhausted | `I18nError::PoolExhausted` |

Disabled features fail closed: `DisabledProvider` advertises `CAP_NONE` and returns `Err(UnsupportedFeature)` on every operation without allocating or falling back to host defaults. `StubProvider` supports toggling individual `CAP_*` flags via `stub_provider_with_flags` and restricting locales via `stub_provider_for_locales` so downstream consumers in #292 and #294 can verify identical signatures and error paths offline on native and Wasm.

## 5. Opt-in HTTP `Accept-Language` Negotiation (`std::i18n::http`, #297)

HTTP language negotiation lives in a dedicated opt-in module (`use std::i18n::http`) and is **never** imported by `std::http`. Applications that do not opt into negotiation pay zero per-request allocation, zero code size, and zero new effects on the `std::http` parser/serializer hot path.

### 5.1 Precedence, Bounded Parsing, and Matching

1. **Explicit override (`LocaleOverride`):** `select_override(route_locale, user_locale)` prioritizes an explicit URL/route choice (`OverrideRoute`) ahead of a stored user/cookie preference (`OverrideUser`), and both ahead of `Accept-Language`.
2. **Weighted `Accept-Language` ranges (RFC 9110 §12.5.4 / §12.4.2):** Repeated `Accept-Language` header fields are parsed in appearance order under explicit limits (`MAX_ACCEPT_LANGUAGE_RANGES = 32`, `MAX_ACCEPT_LANGUAGE_BYTES = 1024`, plus `tag::ParseLimits`). Quality values (`q` / `Q`) are parsed strictly into integer thousandths (`0..=1000`). Ranges are evaluated in strictly descending `q` order with stable tie resolution preserving appearance order across repeated fields.
3. **Specific exclusions (`q=0`) and wildcards (`*`):** A `q=0` range excludes any supported candidate matching its RFC 4647 §3.3.1 prefix (after optional pinned IANA alias resolution) unless a strictly more specific `q>0` range matches that candidate; on equal specificity, exclusion wins safely. A wildcard `*` (`q>0`) prefers the configured default if supported and non-excluded, otherwise the first non-excluded supported entry, and **never** selects an explicitly excluded representation.
4. **RFC 4647 §3.4 lookup:** Each positive range matches supported tags using canonical equality (with pinned IANA aliases when `AliasesApplyRegistry` is active) and progressive right-to-left truncation without dangling singletons (`truncate_tag_once`).
5. **Pure native/Wasm parity:** `select_language_pure` performs the complete decision with zero pool allocation and zero runtime calls, producing byte-for-byte identical decisions on Cranelift, LLVM release, and freestanding WebAssembly (`wasm32-unknown-unknown`) verified against [`accept-language-v1-vectors.json`](../../crates/trout-cli/tests/fixtures/i18n/accept-language-v1-vectors.json).

### 5.2 Distinct Outcomes and When to Use Default (`200`), Choice (`300`), or Reject (`406`)

`NegotiationDecision.outcome` distinguishes every non-match path explicitly:

| Outcome | Meaning | Default (`default_negotiation_config`) | Strict API (`strict_negotiation_config`) | Choice endpoint (`choice_negotiation_config`) |
| --- | --- | --- | --- | --- |
| `OutcomeMatched` | Explicit override or positive `Accept-Language` range matched | Serve matched (`200`) | Serve matched (`200`) | Serve matched (`200`) |
| `OutcomeAbsent` | No `Accept-Language` header (or zero ranges) and no override | `FallbackUseDefault` (`200`) | `FallbackUseDefault` (`200`) | `FallbackOfferChoice` (`300`) |
| `OutcomeUnsupported` | Valid ranges supplied, none matched supported locales | `FallbackUseDefault` (`200`, skipping any `q=0` default) | `FallbackReject406` (`406`) | `FallbackOfferChoice` (`300`) |
| `OutcomeAllExcluded` | Every supported locale excluded via `q=0` or `*;q=0` | `FallbackReject406` (`406`) | `FallbackReject406` (`406`) | `FallbackReject406` (`406`) |
| `OutcomeMalformed` | Invalid syntax, invalid `q`, invalid tag, or exceeded bounds | `FallbackUseDefault` (`200`) | `FallbackReject406` (`406`) | `FallbackOfferChoice` (`300`) |

**Guidance for choosing a fallback policy:**

- **Use `FallbackUseDefault` (`200 OK`):** Standard HTML pages and public web apps where serving a canonical default language (with `Content-Language` and `Vary: Accept-Language`) is better than breaking navigation when a browser sends no header, an unsupported locale, or a malformed header.
- **Use `FallbackOfferChoice` (`300 Multiple Choices`):** Locale-selector landing pages or region-picker entry routes where the server wants to present an explicit list of supported locales/links rather than guessing when the request has no matching preference.
- **Use `FallbackReject406` (`406 Not Acceptable`):** Strict content-negotiated APIs, legal/regulated localized documents where substituting another language is unacceptable, and **`OutcomeAllExcluded`** (when the client explicitly sent `*;q=0` or excluded every available representation with `q=0`).

### 5.3 Cache Correctness and Privacy Rules

- **`Content-Language`:** `apply_response_headers` / `apply_to_response` sets `Content-Language` to the canonical selected BCP 47 tag whenever `has_selected` is true (omitted on `300`/`406` responses with no selected representation).
- **`Vary: Accept-Language`:** Whenever negotiation consulted `Accept-Language` (including `OutcomeAbsent`, `OutcomeUnsupported`, `OutcomeMalformed`, and `OutcomeAllExcluded`), `cache.vary_accept_language` is `true` and `apply_response_headers` merges `Accept-Language` into existing `Vary` headers without duplicating entries (preserving existing fields such as `Vary: Accept-Encoding`) and keeping `Vary: *` intact. Explicit route overrides (`OverrideRoute`) leave `Vary` untouched because the URL itself selects the representation.
- **Personalized responses (`Cache-Control: private`):** When selection comes from `OverrideUser`, `cache.is_personalized` is `true` and `apply_response_headers` calls `enforce_private_cache_control`, stripping `public` and `s-maxage` directives and ensuring `private` is present so shared caches never store or leak a personalized representation.
- **Redacted logging:** `NegotiationError`, `NegotiationDecision`, and `format_redacted_summary` never retain or print raw `Accept-Language` header values or client-supplied unvalidated tags.

