# Typed Message Catalogs and Plural Validation (`trout.i18n.catalog.v1`, #298)

This document specifies the opt-in message catalog source subset, compiler validation diagnostics (`trout i18n check` / `trout i18n compile`), deterministic `.rodata` table layout, and pool-bounded runtime (`std::i18n::catalog`) built on top of the versioned I01 provider contract ([`docs/design/i18n-contract-v1.md`](i18n-contract-v1.md)).

## 1. Goals & Invariants

1. **Opt-in & zero overhead when unused:** Neither `std::i18n` nor unrelated builds import `std::i18n::catalog`; programs that do not use compiled catalogs retain zero `std__i18n__catalog__` symbols.
2. **Immutable `.rodata` tables:** Compiled catalogs are packed into read-only `Str` tables (`CompiledCatalog`) with zero mutable global state and zero initialization allocation, allowing concurrent tasks and locales to share tables without locks or copies.
3. **No runtime expression evaluation:** Source patterns are validated and lowered at compile time into flat literal and typed-placeholder segments. Arbitrary expressions (for example `{count + 1}`) are rejected at compile time.
4. **Plain text vs. HTML escaping boundary:** Catalog rendering produces plain UTF-8 data (`RenderedMessage.text`). User-supplied placeholder values are copied verbatim and are never re-parsed for `{...}` placeholders or interpreted as markup. HTML escaping (`catalog::escape_html_boundary`) is strictly an explicit rendering-boundary step outside the catalog runtime.
5. **Deterministic builds:** Unchanged inputs produce byte-for-byte identical `.tr` modules (sorted locales, sorted message IDs, canonical CLDR branch order, deduplicated string pool, and canonical `trout fmt` output).

## 2. Documented Message Subset (`trout.i18n.catalog.v1`)

### 2.1 Manifest (`catalogs.json`)

```json
{
  "schema": "trout.i18n.catalog.v1",
  "catalog_id": "checkout",
  "source_locale": "en-US",
  "locales": ["en-US", "fr-FR", "fr-CA", "ar-EG", "pl-PL"],
  "fallbacks": {
    "fr-CA": "fr-FR"
  },
  "files": {
    "en-US": "en-US.json",
    "fr-FR": "fr-FR.json",
    "fr-CA": "fr-CA.json",
    "ar-EG": "ar-EG.json",
    "pl-PL": "pl-PL.json"
  }
}
```

- `schema`: must be `"trout.i18n.catalog.v1"`.
- `source_locale`: valid BCP 47 tag listed in `locales`; defines the authoritative message IDs, required flags, placeholder names/types, and plural selectors.
- `fallbacks`: optional explicit locale fallback map; strictly checked for cycles (`I18N011`) and unknown targets (`I18N012`).
- Target catalog selection: pass `--locales L1,L2,...` to `trout i18n compile` to emit only the configured target locales into the generated table.

### 2.2 Per-Locale Source File

```json
{
  "locale": "en-US",
  "messages": {
    "greeting.simple": { "required": true, "text": "Hello {{literal}}" },
    "welcome.title": {
      "required": true,
      "placeholders": { "name": "text" },
      "text": "Welcome, {name}!"
    },
    "cart.items": {
      "required": true,
      "placeholders": { "count": "plural", "total": "currency" },
      "plural": {
        "selector": "count",
        "cases": {
          "one": "{count} item ({total})",
          "other": "{count} items ({total})"
        }
      }
    },
    "optional.banner": { "required": false, "text": "Free shipping today" }
  }
}
```

- **Stable IDs:** `[a-z][a-z0-9._-]*` (max 128 bytes), sorted lexicographically for $O(\log M)$ binary search.
- **Typed placeholders:** `"text"` (`Str`), `"int"` (`i64`), `"decimal"` (`DecimalAmount`), `"plural"` (`DecimalAmount`), `"currency"` (`CurrencyAmount`), `"date"` (`ZonedDateInput`).
- **Literal escaping:** `{{` produces `{` and `}}` produces `}`. Unmatched `{`/`}`, empty `{}`, or arbitrary expressions are compile errors (`I18N007`).
- **Cardinal plurals:** Selector must reference a declared `"plural"`, `"decimal"`, or `"int"` placeholder. Allowed branch keys are strictly the CLDR cardinal categories `zero`, `one`, `two`, `few`, `many`, `other`, and `"other"` is mandatory (`I18N008` / `I18N009`).

## 3. Stable Compile-Time Diagnostics

Every diagnostic emitted by `trout i18n check` and `trout i18n compile` (plain text and `--json`) includes `code`, `file`, `line`, `column`, `message`, and `message_id` (when message-scoped):

| Code | Condition |
| --- | --- |
| `I18N001` | Invalid JSON, missing required manifest/file field, invalid message ID, or `--check` drift |
| `I18N002` | Invalid BCP 47 locale tag or mismatched file `locale` header |
| `I18N003` | Duplicate message ID in a locale file or colliding generated binding identifier |
| `I18N004` | Unknown message ID in a target locale (absent from `source_locale`) |
| `I18N005` | Missing mandatory translation (`required: true`, default) in a target locale |
| `I18N006` | Placeholder name/type drift against `source_locale` or undeclared `{placeholder}` in pattern |
| `I18N007` | Malformed pattern syntax (unmatched braces, empty `{}`, or arbitrary runtime expression) |
| `I18N008` | Invalid CLDR cardinal plural category |
| `I18N009` | Missing mandatory `"other"` plural branch |
| `I18N010` | Plural structure/selector drift, duplicate plural category, or non-numeric selector |
| `I18N011` | Fallback cycle detected (reports exact cycle path) |
| `I18N012` | Unknown fallback target locale, unknown `--locales` target, or missing locale file |

## 4. Runtime Semantics (`std::i18n::catalog`)

- **Exact plural operands:** `render_message` and `render_message_into` convert `MsgDecimal` / `MsgInt` / `MsgCurrency` selectors into exact `provider::PluralOperands` preserving integer magnitude, `i_mod_100`, `v` (visible fraction digit count), `w` (non-zero fraction digit count), `f`, and `t` — ensuring Arabic (`ar-EG`, where `1.0` -> `one` and `1.5` -> `other`) and Polish (`pl-PL`, where `0` -> `many`, `1` -> `one`, `1.0` -> `other`, `2` -> `few`, `2.0` -> `other`) match CLDR UTS #35 rules identically across native and WebAssembly targets.
- **Fallback chain:** Resolves the requested locale via RFC 4647 lookup, then walks explicit compiled fallbacks (`fallback_idx`, cycle-bounded), CLDR-style `lookup::catalog_parent` (stopping at script boundaries like `zh-Hant` / `sr-Latn`), and finally `source_locale` when `options.allow_source_fallback` is true.
- **Missing keys:** Controlled explicitly by `MissingKeyPolicy` (`MissingKeyError` -> `Err(provider::MissingData)` by default; `MissingKeyFallbackId` -> renders the message ID string).
- **Exact-capacity buffers and pools:** `render_message` allocates exact 1× output bytes in `mut p: @stack` (returning `Err(BufferTooSmall)` if `options.max_output_bytes` is exceeded or `Err(PoolExhausted)` if `p` lacks capacity). `render_message_into` writes directly into a caller `Bytes` buffer (succeeding when `needed == dst.len` and returning `Err(BufferTooSmall)` when `needed > dst.len`).
- **Shared cross-implementation fixtures (#292 / #294):** [`crates/trout-cli/tests/fixtures/i18n/catalog-v1-vectors.json`](../../crates/trout-cli/tests/fixtures/i18n/catalog-v1-vectors.json) publishes the shared Arabic, Polish, English, French, and Japanese plural and rendered-message test vectors.
