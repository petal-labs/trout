# Trout standard library

Import a module with `use std::name`. Use a module alias to qualify several calls, or import a single function under a local name such as `clean_text`. This example trims a UTF-8 string, builds a greeting in a caller-owned pool, and writes it to stdout.

```trout
use std::str::trim as clean_text
use std::fmt
use std::io

fn main() -> i64 ! IO {
    pool p = StackPool::fixed(128)
    let greeting = match fmt::concat(mut p, "Hello, ", clean_text("  Trout  ")) {
        Ok(s) => s,
        Err(_) => return 1,
    }
    if io::stdout_text(greeting) == greeting.len { 0 } else { 1 }
}
```

The CLI contains a copy of the standard sources. A toolchain can also ship a `std/` tree next to its executable, under its installation prefix, or at `share/trout/std/`. Set `TROUT_STD_PATH` to select a specific source tree. Package search paths cannot shadow this namespace. The spec lock records the reachable modules and their transitive contracts.

## Text, bytes, and numbers

| Module | Operations and conventions |
| --- | --- |
| `std::str` | `slice(s, lo, hi)` checks both UTF-8 boundaries of a half-open byte range; inspect boundaries with `is_char_boundary`, `floor_char_boundary`, and `ceil_char_boundary`. `find`, `find_from`, and `rfind` return byte offsets or `-1`; `count` counts non-overlapping occurrences; `compare` orders UTF-8 strings lexicographically (matching `bytes::compare`). `char_count` counts Unicode scalars; `next_char`, `next_codepoint`, and `prev_codepoint` step forward/backward by scalar; `from_utf8_lossy(mut p, bytes)` decodes arbitrary bytes with WHATWG maximal-subpart `U+FFFD` replacement in a single 1× pool allocation. Use `contains`, `starts_with`, `ends_with`, `strip_prefix`, `strip_suffix`, `is_empty`, `is_ascii`, and Unicode whitespace `trim`, `trim_start`, or `trim_end` on existing text. `char_from_u32`, `replacement_char`, and `encode_utf8` are re-exported from `std::text`. |
| `std::bytes` | `slice`, `find`, `split`, `contains`, prefix/suffix checks, and ASCII `trim` work on arbitrary bytes. `is_utf8` validates a buffer. `Bytes::into_str(move b)` and `Bytes::into_str_prefix(move b, len)` validate UTF-8 in place and freeze an owned, unaliased buffer into an immutable `Str` with zero extra allocation (`E0320` enforces move-once anti-aliasing). `index_of_byte`, `equal`, and unsigned lexicographic `compare` inspect bytes. `fill` and `copy_into` write into an existing buffer. Endian codecs (`read_*_{le,be}` / `write_*_{le,be}`) cover signed and unsigned 16-, 32-, 64-, and 128-bit integers as well as exact `f32` and `f64` bit patterns. Reads return `None` and writes return `false` when the value does not fit. |
| `std::text` | Defines the validated Unicode scalar type `Char` (`is_valid_scalar`, `char_from_u32`, `replacement_char`, `Char::as_u32`, `Char::as_i64`, `Char::utf8_len`, `Char::is_ascii`, `Char::eq`), UTF-8 encoder `encode_utf8(c, mut dst, at)`, and WHATWG maximal-subpart decoder `decode_lossy_step`. Generic `matches_at[T]`, `find[T]`, `find_from[T]`, and UTF-8 `decode[T]` supply shared string and byte operations. `lead_width` returns 1–4 for a valid leading byte and 0 for a continuation or invalid lead. Both `str` and `bytes` expose `next_codepoint(s, at)`, returning `Some((scalar, next_offset))` for a valid next scalar. |
| `std::fmt` | `writer(mut p, capacity)` creates a bounded `Writer`. Its methods write text, characters (`write_char`), bytes, lines, signed and unsigned decimal (including `i128` and `u128`), hex, `f32`/`f64` floats, or booleans. Check the returned boolean and inspect `written()` and `remaining()`. `finish_view()` shares the writable storage, `finish(mut p)` copies an immutable UTF-8 snapshot, `w.into_str()` / `fmt::into_str(move w)` consumes an unaliased writer to freeze its written UTF-8 prefix in place with zero extra allocation, and `clear()` resets the cursor. `join`, `format_*`, and checked `parse_*` cover all integer widths (including `i128`/`u128`) and `f32`/`f64`. The `i64::parse`, `u64::parse`, `f64::parse`, and `fmt::concat*` spellings resolve into this module. |
| `std::unicode` | `version()` reports the pinned Unicode version (17.0.0). Scalar predicates cover alphabetic, alphanumeric, numeric, whitespace, control, punctuation, uppercase and lowercase properties. `lower_char`, `upper_char`, and `fold_char` return a `CaseMapping` of one to three scalars with `len` and `get(index)`. Explicit UAX #15 normalization (`nfc`, `nfd`, `nfkc`, `nfkd`, `normalize`, `normalize_with`) and normalized-state checks (`quick_check`, `quick_check_char`, `is_normalized`, `is_normalized_with`, `is_nfc`, `is_nfd`, `is_nfkc`, `is_nfkd`, `combining_class`, `is_composition_excluded`) live in `std::unicode::norm` + `std::unicode::norm_tables` (zero table retention when unused) with caller-owned output and scratch pools, explicit `NormLimits` (`max_output_bytes`, `max_segment_scalars`), non-quadratic `O(m)` canonical ordering and composition, and algorithmic Hangul handling. |
| `std::i18n` | Portable internationalization contract (`trout.i18n.contract.v1`, major 1 / minor 0) split into `std::i18n::tag`, `std::i18n::lookup`, `std::i18n::provider`, and `std::i18n::stub`. Pure zero-allocation `parse_tag` / `parse_tag_with_limits` parses bounded BCP 47 (RFC 5646) tags (`MAX_TAG_BYTES = 128`, `MAX_SUBTAGS = 32`, `MAX_VARIANTS = 8`, `MAX_EXTENSIONS = 8`, `MAX_EXTENSION_KEYS = 16`, `MAX_PRIVATE_USE = 16`) including scripts, regions, variants, `-u-`/`-t-`/other extensions, private use, and all 17 irregular + 9 regular grandfathered forms while rejecting duplicate variants, duplicate singletons, and duplicate extension keys. `canonicalize` distinguishes syntactic case/order normalization from pinned IANA Language Subtag Registry (`2025-08-25`) aliases (`AliasStatus`) and actual support. `lookup_locale` / `lookup_locale_with_zone` / `resolve_with_provider` implement RFC 4647 §3.4 lookup (`truncate_tag_once` never leaves a dangling singleton) with explicit `UnsupportedLocalePolicy`, `ExtensionPolicy`, `AliasPolicy`, writing direction (`TextDirection`), validated explicit IANA time zones (`validate_time_zone`), and `LocaleContext` — keeping RFC 4647 tag truncation distinct from CLDR-style `catalog_parent` script-boundary inheritance (`zh-Hant`, `sr-Latn`). Defines versioned typed inputs (`DecimalAmount`, `CurrencyAmount`, `PluralOperands` preserving exact integers > 2⁵³ and visible fraction digits, `ZonedDateInput`, `CollationOptions`, `MessageRequest`/`MessageArg`), `spec LocaleProvider` with caller-owned pool lifetimes (`@p ! Alloc(p)`), and offline `StubProvider` / `DisabledProvider` without ambient state or locale databases. [Contract v1](../docs/design/i18n-contract-v1.md) · [API](../std/i18n.tr) · [Offline example](../examples/runnable/i18n_contract.tr) · [Shared fixtures](../crates/trout-cli/tests/fixtures/i18n/contract-v1-vectors.json) · [Integration tests](../crates/trout-cli/tests/std_i18n.rs) |
| `std::i18n::http` | Strictly opt-in HTTP `Accept-Language` content negotiation (RFC 9110 §12.5.4 / §12.4.2 / §12.5.5, RFC 4647 §3.4) kept completely out of `std::http`'s default parser hot path. Defines precedence (`OverrideRoute` > `OverrideUser` via `select_override` > weighted `Accept-Language` ranges > configured default), bounded parsing (`MAX_ACCEPT_LANGUAGE_RANGES = 32`, `MAX_ACCEPT_LANGUAGE_BYTES = 1024`), integer thousandths quality values (`parse_q_thousandths` in `0..=1000`), stable tie resolution across repeated header fields, specificity-based `q=0` exclusions (never picked via `*` wildcard fallback), and separate `OutcomeMatched`, `OutcomeAbsent`, `OutcomeMalformed`, `OutcomeAllExcluded`, and `OutcomeUnsupported` classifications with explicit `FallbackUseDefault` (`200`), `FallbackOfferChoice` (`300`), and `FallbackReject406` (`406`) presets (`default_negotiation_config`, `strict_negotiation_config`, `choice_negotiation_config`). `select_language_pure` is zero-allocation and runs identically on native and freestanding WebAssembly; `negotiate_headers` / `negotiate_request` / `negotiate_header_values` return a redacted `NegotiationDecision` and `LocaleContext`. `apply_response_headers` / `apply_to_response` emit `Content-Language`, merge `Vary: Accept-Language` while preserving existing `Vary` values (e.g. `Accept-Encoding`) and keeping `Vary: *` intact, and call `enforce_private_cache_control` (stripping `public` and `s-maxage`, enforcing `private`) on personalized `OverrideUser` responses. `format_redacted_summary` formats low-cardinality logs without exposing raw client preferences. [Design & fallback guide](../docs/design/i18n-contract-v1.md#5-opt-in-http-accept-language-negotiation-stdi18nhttp-297) · [API](../std/i18n/http.tr) · [Shared fixtures](../crates/trout-cli/tests/fixtures/i18n/accept-language-v1-vectors.json) · [Integration tests](../crates/trout-cli/tests/std_i18n_http.rs) |
| `std::i18n::catalog` | Opt-in pool-bounded runtime for typed message catalogs compiled by `trout i18n compile` (`trout.i18n.catalog.v1`). `CompiledCatalog` packs locale metadata, sorted message IDs ($O(\log M)$ binary search), CLDR cardinal plural branches, and flat literal/placeholder segments into immutable `.rodata` `Str` tables with zero mutable global state so concurrent locales share tables safely. `render_message` and fixed-buffer `render_message_into` enforce compiled placeholder types, preserve exact decimal digits and visible fraction counts (`PluralOperands`) for `LocaleProvider::select_plural` (including Arabic and Polish CLDR cardinal rules), walk explicit acyclic fallbacks + `catalog_parent` chains, enforce `MissingKeyPolicy` (`MissingKeyError` / `MissingKeyFallbackId`), and report exact-capacity `BufferTooSmall` / `PoolExhausted` failures without runtime expression evaluation. Keeps user placeholder text strictly as plain data; apply `escape_html_boundary` explicitly at HTML rendering boundaries. [Catalog v1 spec](../docs/design/i18n-catalog-v1.md) · [API](../std/i18n/catalog.tr) · [Shared fixtures](../crates/trout-cli/tests/fixtures/i18n/catalog-v1-vectors.json) · [Integration tests](../crates/trout-cli/tests/std_i18n_catalog.rs) |
| `std::i18n::web` | Strictly opt-in pure-Trout SSR & browser hydration contract helpers (`trout.i18n.hydration.v1`, zero JS imports) paired with the optional ECMA-402 `Intl` JS host adapter (`web/trout-i18n-intl.mjs`). Carries resolved `locale`, writing direction (`lang`/`dir`), explicit `calendar`, `numbering_system`, and validated IANA `time_zone`, `ProviderCapabilities`, and `host_data_fingerprint` across SSR and hydration (`HydrationState`, `HydrationSlots`, `validate_hydration_state`, `check_hydration_compatibility`, `serialize_hydration_json`, `render_page_html`), applying `escape_html_boundary` and script-safe JSON escaping (`\u003c`, `\u003e`, `\u0026`). Pure zero-allocation helpers compile directly to freestanding `wasm32-unknown-unknown` and preserve exact decimals and `i64` values above 2⁵³ across the Wasm bridge. The optional JS adapter provides bounded LRU formatter caching keyed by complete effective options, request-scoped isolation, capability/option probing without host-default fallbacks, SSR text preservation on version/capability/host-data mismatches, grapheme-safe caret/selection/composition and locale-aware CJK wrapping (`wrapTextLocaleAware`), static browser execution without a native service, and zero initialization on unrelated pages (`hydratePageIfPresent`). [Web Intl v1 spec](../docs/design/i18n-web-intl-v1.md) · [Support matrix & rendering evidence](../docs/design/i18n-support-matrix-v1.md) · [API](../std/i18n/web.tr) · [JS adapter](../web/trout-i18n-intl.mjs) · [Executable example](../examples/wasm/i18n/README.md) · [Full pipeline sample](../examples/runnable/i18n_full_pipeline.tr) · [Shared fixtures](../crates/trout-cli/tests/fixtures/i18n/host-intl-v1-vectors.json) · [Integration tests](../crates/trout-cli/tests/std_i18n_web.rs) |
| `std::i18n::native` | Strictly opt-in pure-Trout native locale provider (`NativeProvider` implementing `spec LocaleProvider`) over reproducible offline CLDR 48.0 `TRLD1` data bundles (`std::i18n::native_data`, generated by `ci/generate-cldr-data.py` with zero external crates, zero `unsafe` code, and zero retention in no-use binaries). Supports explicit locale subsetting with automatic parent-locale closure and feature gating (`native_provider`, `native_provider_with_features`, `native_provider_disabled`), validates schema version, exact length, and FNV-1a integrity checksums in `load_bundle` with zero partial state on error, separates immutable `.rodata` data from caller-owned `@p ! Alloc(p)` pools, and ships the initial 6-locale matrix (`en-US`, `fr-FR`, `tr-TR`, `ar-EG`, `pl-PL`, `ja-JP`) with Unicode-3.0 provenance. Formats exact bounded `DecimalAmount` and `CurrencyAmount` inputs with zero binary float conversion (preserving integers `> 2⁵³`, explicit scale `[-32, 32]`, all 5 `RoundingMode`s, explicit `NegativeZeroPolicy`, CLDR `currencySpacing` NBSP, currency-specific precision, and `validate_finite_f64` non-finite rejection), selects CLDR 48.0 cardinal plurals (including explicit display-rounding helpers `round_decimal_for_display`, `plural_operands_for_display`, `select_plural_for_display`), and provides zero-allocation measure/write APIs (`measure_decimal`, `format_decimal_into`, `measure_currency`, `format_currency_into`) that preserve exact-fit writes and leave `dst` untouched on `BufferTooSmall` without altering `std::fmt` wire output. [Native provider spec](../docs/design/i18n-native-provider-v1.md) · [API](../std/i18n/native.tr) · [Data manifest](../data/i18n/cldr-48-manifest.json) · [Pinned vectors](../crates/trout-cli/tests/fixtures/i18n/native-numbers-v1-vectors.json) · [Swap example](../examples/runnable/i18n_native_swap.tr) · [Integration tests](../crates/trout-cli/tests/std_i18n_native_numbers.rs) |
| `std::regex` | Pure-Trout linear-time Thompson NFA / PikeVM regular expression engine (`O(m · n)` worst-case time, immune to catastrophic backtracking). `compile(mut p, pattern)` and `compile_with(mut p, pattern, Options)` enforce `max_program_size` and `max_nesting_depth` budgets before allocating from `p`, returning typed `RegexError` (`SyntaxError`, `UnsupportedFeature`, `ProgramTooLarge`, `NestingTooDeep`, `RegexPoolFull`). Supports RE2 / Rust `regex` syntax including character classes `[...]` / `[^...]`, escapes (`\d`, `\w`, `\s`, `\xHH`, `\u{...}`), Unicode general categories (`\p{L}`, `\p{Nd}`, `\p{Zs}`, `\P{...}`) backed by `std::unicode`, greedy/lazy quantifiers (`*`, `+`, `?`, `{n,m}`, `*?`, `+?`, `??`, `{n,m}?`), assertions (`^`, `$`, `\A`, `\z`, `\b`, `\B`), inline flags (`(?i)`, `(?m)`, `(?s)`, `(?-i)`), alternation, and capturing/non-capturing groups; rejects backreferences, lookaround, and possessive quantifiers with `UnsupportedFeature`. Pure `is_match`, `find`, and `find_from` match without caller pools; `find_all`, `captures` (`group(i)`, `group_count()`), `replace` / `replace_all` (`$0`, `$1`..`$9`, `${n}`, `$$`), `split`, and single-pass multi-pattern `RegexSet` (`compile_set`, `matches`) allocate results in the caller's pool. |
| `std::utf16` | `utf8_to_utf16(mut p, s)` returns UTF-16 units. `utf8_to_utf16_into(s, mut dst)` returns the number written and leaves a short destination intact. `utf16_to_utf8_strict` reports an unpaired surrogate, and `utf16_to_utf8_lossy` replaces each one with U+FFFD. `utf16_to_wtf8` and `wtf8_to_utf16` round-trip arbitrary UTF-16 sequences through `Bytes`. The decoder rejects malformed or noncanonical WTF-8. |
| `std::option`, `std::result` | Both modules export `unwrap_or`, `map` and `and_then`. Option adds `is_some` and `is_none`. Result adds `is_ok`, `is_err` and `map_err`. Callback effects propagate to the caller. An absent optional value or the opposite result variant skips the callback. |
| `std::math` | Exports IEEE-754 constants (`PI`, `TAU`, `FRAC_PI_2`, `FRAC_PI_4`, `E`, `LN_2`, `LN_10`, `SQRT_2`, `INFINITY`, `NEG_INFINITY`, `NAN`, `EPSILON`), inspection/rounding helpers (`abs`, `min`, `max`, `sqrt`, `cbrt`, `hypot`, `copysign`, `mul_add`, `is_finite`, `is_infinite`, `is_normal`, `is_subnormal`, `is_nan`, `canonical`, `trunc`, `floor`, `ceil`, `round`, `clamp`, `signum`), and pure-Trout deterministic fdlibm transcendentals (`sin`, `cos`, `tan`, `asin`, `acos`, `atan`, `atan2`, `sinh`, `cosh`, `tanh`, `exp`, `exp2`, `expm1`, `ln`, `log2`, `log10`, `ln_1p`, `powf`, `powi`; `powi` accepts every `i64` exponent), exponent decomposition (`frexp(x) -> (fraction, exponent)` with `0.5 <= |fraction| < 1`, and `ldexp(x, n)` with a single rounding at the subnormal boundary for any `i64` `n`), `sin_cos(x) -> (sin, cos)` (one shared reduction, bit-identical to `sin`/`cos`), `to_radians(x)`/`to_degrees(x)` (double-double factors, ≤1 ULP, no premature overflow), `fmod(x, y)` (truncated quotient, sign of `x`) and `remainder(x, y)` (nearest-even quotient, `|r| <= |y|/2`; `fmod(7.0, 2.0) == 1.0` but `remainder(7.0, 2.0) == -1.0`), both exact with at most 205 reduction steps, `round_ties_even(x)` (halfway cases go to the even integer: `round(2.5) == 3.0` but `round_ties_even(2.5) == 2.0`), and `next_up(x)`/`next_down(x)` (adjacent representable value; zeros step to the smallest subnormal, the finite extremes step to infinity, infinities saturate, NaN is canonical) accurate to ≤1 ULP with canonical quiet NaN (`0x7ff8000000000000`) across MIR, Cranelift, LLVM, and Wasm. `asinh`, `acosh`, `atanh` and `log(x, base)` (valid bases are positive, finite and not 1; otherwise NaN) are ≤1 ULP. Integer helpers include `min_i64`, `max_i64`, `clamp_i64`, `abs_i64`, and `gcd`. |

For strings, `split` / `split_once` separate the first match and `rsplit_once` separates the last match. Start `next_split` or `next_line` at byte zero and pass the returned cursor back until `None`. A nonempty split delimiter preserves empty fields. An empty delimiter yields individual scalars. `split_all`, `split_whitespace`, and `lines` collect views into a pool-backed slice. Case folding in `eq_ignore_ascii_case`, `to_ascii_lower`, and `to_ascii_upper` affects ASCII only. The case conversions, `repeat`, `replace`, and `from_utf8_lossy` take an output pool; `replace` and `from_utf8_lossy` freeze their result in place with a single 1× pool allocation via `Bytes::into_str`.

### Unicode text and formatting

Use `unicode::to_lowercase(mut p, s)` and `to_uppercase` for locale-independent full case conversion. `eq_fold` compares full case folds, and `find_fold` returns the original UTF-8 byte offset or `-1`. A scalar can expand during folding, as in `ß` and `ss`. `next_grapheme` and `prev_grapheme` return a borrowed extended grapheme cluster and an updated byte cursor. `grapheme_count` implements UAX #29. For terminal columns, use `char_width`, `grapheme_width`, or `str_width`. Combining marks contribute zero columns and wide CJK characters occupy two. The family emoji 👨‍👩‍👧‍👦 forms one cluster spanning two columns.

For explicit UAX #15 Unicode 17.0.0 normalization without changing `Str` equality, hashing, identifiers, or case folding, use `unicode::nfc`, `nfd`, `nfkc`, `nfkd`, `normalize`, or `normalize_with(mut out, mut scratch, form, s, limits)` along with `quick_check`, `is_normalized`, `is_normalized_with`, `is_nfc`, `is_nfd`, `is_nfkc`, and `is_nfkd`. Normalized output allocates a single exact-fit `Str` in `out` while keeping temporary segment state strictly in `scratch` (zero scratch allocation when `quick_check` returns `QcYes`), preserves the input on typed `NormError` (`OutputLimitExceeded`, `SegmentLimitExceeded`, `ScratchPoolFull`, `OutputPoolFull`, `InvalidLimits`), uses `O(m)` stable counting sort and single-pass blocked composition on long combining runs, and never inserts U+034F (CGJ) stream-safe characters. Regenerate tables deterministically from the pinned Unicode 17.0.0 `UCD.zip` (`2066d1909b2ea93916ce092da1c0ee4808ea3ef8407c94b4f14f5b7eb263d28e`) via `python3 ci/generate-unicode-tables.py path/to/UCD.zip [--check]`. [Normalization API](../std/unicode/norm.tr) · [Conformance tests](../crates/trout-cli/tests/std_unicode_norm.rs)

`str::trim_matches`, `trim_start_matches` and `trim_end_matches` take a scalar predicate and return a view. `replace_n(mut p, s, from, to, limit)` replaces up to `limit` nonoverlapping occurrences. An empty pattern matches scalar boundaries. `escape_debug` escapes quotes, backslashes, controls and other nonprinting characters. `pad_left` and `pad_right` accept a destination pool, text, target column width, and fill character.

`Writer::write_padded(s, width, fill, align)` supports `fmt::Left`, `Right`, and `Center`. A wide fill uses an ASCII space for a leftover column. A zero-width fill can only be used when no padding is needed. `write_hex_upper`, `write_hex_padded`, `write_bin`, `write_oct` and `write_radix` format unsigned integers. `parse_radix` accepts bases 2 through 36. The `parse_*` and `format_*` families also cover `i8`, `i16`, `i32`, `u8`, `u16`, `u32` and `usize`. Parsing outside a type's range returns `None`. `write_f64_fixed(x, decimals)` rounds to nearest, ties to even. A negative precision or insufficient capacity returns `false` and preserves the writer.

`bytes::copy_within(mut b, lo, hi, dest)` accepts overlapping ranges. `bytes::zeroize(mut b)` wipes the specified view even after its last use. `crypto::ct_eq(a, b)` compares equal-length contents in constant time and treats lengths as public. Endian codecs cover signed and unsigned 16-, 32- and 64-bit integers and the exact bits of an `f64`. `bytes::cursor` and `bytes::write_cursor` construct the same `BytesCursor` used by `std::io`. Its typed reads and writes advance the position only on success. `read_slice(n)` borrows the next bytes, `write_slice(data)` writes the entire input, and `set_position(n)` seeks within the backing capacity.

## Slices and collections

`std::slice::split_mut(mut xs, mid)` returns disjoint half-open views, including empty ends, or `None` for an invalid split. `swap` returns `false` for an invalid index. `sort`, `sort_by` and `sort_ord` use an in-place, unstable pattern-defeating quicksort (pdqsort) that allocates nothing from the caller's pools; its pending ranges live in a fixed 2 KB stack buffer. It sorts ranges of 24 or fewer elements by insertion, falls back to heapsort for O(n log n) worst-case time, and takes O(n) time on input that is already ascending or strictly descending. Elements move only by swaps, so the slice is a permutation of its input at every comparator call. Call `insertion_sort` for a stable ordering. `reverse` mutates the slice and `is_sorted` checks its order.

For custom types and custom orders, `std::slice` exports `Ordering` (`Less`, `Equal`, `Greater`), `spec Ord` (implemented for `bool`, integers, and `Str`), zero-allocation comparator helpers `sort_by`, `insertion_sort_by`, `is_sorted_by`, and `binary_search_by` accepting `fn(T, T) -> i64 ! E`, plus `Ord`-bounded wrappers `sort_ord`, `is_sorted_ord`, and `binary_search_ord`.

`find` and `binary_search` return the first matching index or `-1`. Only `binary_search` needs sorted input. Use `contains` for a membership test. `map_slice` and `filter_slice` allocate their results in the supplied pool. `fold`, `any`, and `all` consume callbacks in source order, with `any` and `all` stopping when their result is decided.

The constructors in `std::collections` take a pool and fixed capacity. Allocation failure returns `Err(PoolFull)`. Sequence and map collections expose `len()`, `capacity()`, `is_empty()`, and `clear()`. Type arguments on the constructor carry through to the receiver's methods. For example, a `hash_map[Str, i64]` accepts `map.get("count")` and returns an `Option[i64]`.

| Constructor | Methods |
| --- | --- |
| `vector[T]` | `push`, `pop`, `get`, `set`, `last`, `truncate`, `is_full`, and `extend_slice`. `remove(i)` and `insert(i, value)` keep the order and take linear time. `swap_remove(i)` takes constant time and moves the last item into the gap. `retain(keep)` drops every item for which `keep` returns `false` and returns how many it dropped. `as_slice(mut p)` copies active elements into contiguous storage. |
| `ring_buf[T]` | FIFO `enqueue`, `dequeue`, and `peek`, plus `push_front`, `push_back`, `pop_front`, `pop_back`, `peek_back`, and indexed `get`. |
| `hash_map[K: Hash + Eq, V]` | `insert`, `update`, `get` / `lookup`, `contains_key`, `remove`, and `entry(slot)`. |
| `hash_set[T: Hash + Eq]` | `add`, `contains`, and `discard`. |
| `binary_heap[T]` | Max-heap with `push`, `peek`, `pop`, and `is_full`. Use `push_by` and `pop_by` with the same comparator for a custom priority order. |
| `btree_map[K, V]`, `btree_set[T]` | Implement `slice::Ord` on the key. Lookup, insertion, removal, and range starts take O(log n). `lower_bound(k)` returns the first entry at or above `k`. `upper_bound(k)` returns the first entry above it. Traverse `entries()` or the half-open `range(lo, hi)` with `next()` before modifying the tree. |
| `bit_set` | Stores 64 flags per word. `set`, `clear_bit`, `toggle` and `test` accept bit indices. `count_ones` and `first_set` inspect the set. `union_into` and `intersect_into` update the receiver and require equal capacities. |

`insert` keeps the key you pass, also when it replaces an equal one, so the key must live as long as the map. `update(key, value)` changes the value of an existing key and keeps the stored key, so `key` can come from a pool that lasts for one line or request. It returns `false` when the key is absent. `btree_map` and `lru_cache` have `update` too.

Hash map and hash set keys require `collections::Hash` and `collections::Eq`, which are implemented for `bool`, all signed/unsigned integers, and immutable `Str` (mutable `Bytes` does not implement `Hash`). User-defined structs and enums can implement `collections::Hash` and `collections::Eq` to serve directly as map or set keys. Built-in hashing uses a fixed seed, little-endian integer bytes, and UTF-8 string bytes. The table probes consecutive slots and repairs the probe sequence after removal. To iterate over a map, call `entry(slot)` for slots from zero up to capacity. Equal capacities and equal operation sequences produce equal iteration order on both architectures. A full map accepts an update to an existing key and rejects insertion of a new one.

### Bounded LRU cache

`collections::lru_cache[K, V](mut p, capacity)` reserves all slots and the hash index up front. Keys implement `collections::Hash + Eq`. `get`, `put` and `update` make the key most recently used. `peek` and `contains_key` preserve eviction order. Inserting into a full cache evicts the least recently used key. At capacity zero, `put` returns `false`. `remove` returns the previous value. `clear` resets the cache in constant time and retains its capacity. Hash lookup is expected O(1), and changing a slot's position in the recency list is O(1).

## JSON, encodings, and hashes

`std::json::parse(mut p, text)` validates one value and copies its source into the pool. It accepts up to 128 nested arrays and objects, validates number syntax and Unicode escape pairs, and distinguishes `InvalidJson` from `JsonPoolFull`. A `Value` exposes `kind()`, `is_null()`, `raw()`, `as_bool()`, `as_i64()`, and `as_f64()`. `as_str(mut p)` decodes escapes into caller-owned storage. `child(index)` and `field(key)` return views. Field lookup compares decoded names and returns the first matching member. Use `array_len()`, `object_len()`, `has_field(key)`, or `field_at(mut p, index)` to inspect a container.

`value.serialize(mut p)` produces compact JSON and preserves member order, number spellings, and string escapes. For new output, `json::writer(mut p, capacity)` creates a `JsonWriter`. Open and close arrays or objects, call `key` before an object member, and use `write_str`, numeric writers, `write_bool`, `write_null`, or `write_raw` with a parsed value. Each write returns a boolean. `finish(mut p)` requires one complete root and allocates the immutable result. Budget for both the working buffer and the finished text. The grammar follows [RFC 8259](https://www.rfc-editor.org/rfc/rfc8259).

| Module | Operations and conventions |
| --- | --- |
| `std::encoding` | `hex_encode` produces lowercase hex and `hex_decode` accepts either case. Standard Base64 uses padding and Base64url is unpadded. Standard Base32 (`base32_encode` / `base32_decode`, plus `_nopad` and `base32hex_*`) enforces strict RFC 4648 canonical trailing-bit validation. RFC 7468 PEM (`pem_decode`, `pem_decode_all`, `pem_encode`) extracts `(label, der)` blocks and wraps output at 64 characters. `DerReader` and `DerWriter` parse and emit canonical ASN.1 DER TLVs without indefinite or non-minimal lengths. `encode_uleb128`/`decode_uleb128`, `encode_sleb128`/`decode_sleb128`, and `zigzag_encode`/`zigzag_decode` implement overflow-checked 64-bit varints. `csv_parse_row` accepts one record with optional final CRLF; `csv_format_row` quotes fields as needed. |
| `std::cbor` | RFC 8949 CBOR decoder (`decode`, `decode_deterministic`, `decode_with_options`, `decode_prefix`), Core Deterministic Encoding writer (`CborWriter`), and RFC 8949 §6 JSON interop (`to_json`, `from_json`). |
| `std::hash` | `fnv1a64` and `fnv1a64_str` are non-cryptographic hashes of bytes and UTF-8 text. `crc32` computes IEEE CRC-32, `crc32c` computes Castagnoli CRC-32C, and `adler32` computes the RFC 1950 checksum. `xxhash32(data, seed)` and `xxhash64(data, seed)` accept seeds of the corresponding unsigned width. For a SHA-256 digest, `sha256(mut p, bytes)` returns 32 bytes and `sha256_hex(mut p, bytes)` returns 64 lowercase hex characters. |

### Base32, PEM, DER/ASN.1, and LEB128 (`std::encoding`)

- **Base32 ([RFC 4648](https://www.rfc-editor.org/rfc/rfc4648)):** `base32_encode` / `base32_decode`, `base32_encode_nopad` / `base32_decode_nopad`, `base32hex_encode` / `base32hex_decode`, and `base32hex_encode_nopad` / `base32hex_decode_nopad` with `base32_encoded_len(len, padded)`. Decoders strictly reject non-canonical trailing bits, invalid padding lengths, and out-of-alphabet bytes (`InvalidBase32`).
- **PEM ([RFC 7468](https://www.rfc-editor.org/rfc/rfc7468)):** `pem_decode(mut p, text)` and `pem_decode_all(mut p, text)` return `PemBlock @p { label, der }`, skipping preamble/postamble text and rejecting mismatched `BEGIN`/`END` labels or invalid Base64 bodies (`InvalidPem`). `pem_encode(mut p, label, der)` validates the label and emits 64-character wrapped Base64 lines.
- **Canonical DER / ASN.1:** `der_reader(bytes)` yields a zero-copy `DerReader` with `read_tlv`, `read_tagged`, `read_sequence`, `read_integer`, `read_integer_i64`, `read_octet_string`, `read_bit_string`, `read_oid`, `read_utf8_string`, `read_null`, and `read_bool`, strictly rejecting indefinite lengths (`0x80`), non-minimal lengths, non-minimal integers, non-zero trailing bit-string padding, non-canonical booleans, and invalid UTF-8 (`InvalidDer`). `der_writer(mut p, capacity)` constructs a bounded `DerWriter` emitting canonical minimal DER.
- **Varint / LEB128 & ZigZag:** `encode_uleb128` / `encode_uleb128_into` / `decode_uleb128` (`u64`), `encode_sleb128` / `encode_sleb128_into` / `decode_sleb128` (`i64`), and `zigzag_encode` / `zigzag_decode`. Decoders reject truncated varints with `InvalidVarint` and >64-bit / >10-byte encodings with `VarintOverflow`.

### CBOR (`std::cbor`)

`std::cbor` implements [RFC 8949](https://www.rfc-editor.org/rfc/rfc8949) CBOR over caller-owned pools (`@p ! Alloc(p)`). `cbor::decode(mut p, data)` validates all 8 major types (unsigned, negative, definite and indefinite byte/text strings, definite and indefinite arrays/maps, semantic tags, simple values, and IEEE-754 `f16`/`f32`/`f64` floats) iteratively off the call stack with a configurable nesting limit (`DEFAULT_MAX_DEPTH = 128`), returning a zero-copy `CborValue @p`. `cbor::decode_deterministic(mut p, data)` enforces RFC 8949 §4.2 Core Deterministic Encoding (shortest arguments and floats, canonical `f16` NaN `0x7E00`, definite lengths only, and strictly ascending bytewise lexicographic unique map keys).

Inspect decoded items with `kind()`, `raw()`, `is_null()`, `is_undefined()`, `as_bool()`, `as_u64()`, `as_i64()`, `as_i128()`, `as_neg_arg()`, `as_f64()`, `as_simple()`, `bytes_view()`, `as_bytes(mut p)`, `as_str(mut p)`, `array_len()`, `array_get(i)`, `map_len()`, `map_entry(i)`, `map_get_str(k)`, `map_get_u64(k)`, `map_get_i64(k)`, `tag_number()`, and `tag_value()`. `cbor::writer(mut p, capacity)` emits Core Deterministic CBOR (`write_u64`, `write_i64`, `write_i128`, `write_neg_u64`, `write_bytes`, `write_str`, `write_array_header`, `write_map_header`, `write_tag`, `write_bool`, `write_null`, `write_undefined`, `write_simple`, `write_f16_bits`, `write_f32`, `write_f64`, `write_raw`, `as_bytes`, `finish`). `cbor::to_json(mut p, value)` and `cbor::from_json(mut p, text)` convert between JSON and deterministic CBOR (returning `NotJsonRepresentable` for `NaN`, `±Infinity`, `undefined`, simple values, or non-string map keys).

### JSON documents and streams

`json::pointer(value, path)` selects a value using RFC 6901. The empty pointer selects the root and `~0` and `~1` select literal tildes and slashes in field names. `merge_patch(mut p, target, patch)` applies RFC 7396, including deletion by a null object member. `parse_with_error` reports the error kind, zero-based byte offset, and one-based line and column. `as_u64`, `as_i128` and `as_u128` perform checked integer conversions. The writer accepts `write_i128` and `write_u128`.

`serialize_pretty(mut p, value, indent)` formats a parsed document. `writer_pretty(mut p, capacity, indent)` applies indentation while writing. A completed `JsonWriter` can transfer its buffer to immutable UTF-8 with `into_str()`. For NDJSON, `next_value(text, cursor)` returns a borrowed value and the next byte cursor. `read_next(mut p, mut reader, mut line)` reads from an `io::BufReader` using a reusable bounded line buffer.

### Walking an object in one pass

Each `field(key)` call scans the object from its first member. To read several fields, walk the object once with a cursor. `json::object_cursor(value)` returns `None` for anything but an object. `next_field(mut cursor)` yields each `(Key, Value)` pair in source order. After the last member it returns `None`, and it keeps returning `None` on later calls. `key_is(key, name)` compares the decoded key with `name` in the same way as `field`. `key_raw(key)` returns the undecoded bytes between the quotes. The cursor and keys borrow the document and never allocate. When a key appears more than once, `field` returns the first match, so take the first match if the results must agree.

```trout
use std::json

fn latency(v: json::Value) -> Option[i64] {
    let mut c = json::object_cursor(v)?
    while true {
        let (k, f) = json::next_field(mut c)?
        if json::key_is(k, "latency_ms") {
            return json::as_i64(f)
        }
    }
    None
}
```

### Walking an array in one pass

`json::child(value, i)` scans from the start of the array, so calling it for every index takes quadratic time. Use a cursor to visit each element. `json::array_cursor(value)` returns `None` for anything but an array. `next_element(mut cursor)` yields each element in order without allocating, and returns `None` after the last one.

```trout
use std::json

fn total(v: json::Value) -> Option[i64] {
    let mut c = json::array_cursor(v)?
    let mut sum = 0
    while true {
        match json::next_element(mut c) {
            Some(x) => {
                sum = sum +| json::as_i64(x)?
            },
            None => break,
        }
    }
    Some(sum)
}
```

### CSV

`csv::options()` selects comma, double quotes and strict column counts. Set `delimiter`, `quote`, `comment`, `trim`, `flexible` and `headers` to select the dialect. `csv::reader(mut p, text, options)` and `csv::stream_reader(mut p, move reader, move row_buffer, options)` both expose `next(mut row_pool)`. A row supports positional `get(i)`, header lookup with `field(name)`, and `fields()`. Quoted fields preserve embedded LF or CRLF. Errors include the physical line and column.

`csv::format_row(mut p, fields, options)` emits a CRLF-terminated record. `stream_writer(move sink, move row_buffer, options)` supports bounded writes through `io::Write`. Call `write_row(fields)` and `flush()` to finish sending buffered bytes. The single-record `encoding::csv_parse_row` and `encoding::csv_format_row` are also available.

### TOML

`toml::parse(mut p, text)` builds a flat document arena with a nesting limit of 64. `parse_budget(text)` reports the allocation required for a syntactically valid input. `doc.get("package.name")` accepts dotted and quoted keys. Use `root()`, `field(name)` and `child(index)` to navigate tables, arrays and arrays of tables. Scalar accessors include `as_i64()`, `as_f64()`, `as_bool()`, `as_str(mut p)`, `as_date()`, `as_time()` and `as_datetime()`. Views retain the original spelling for inspection with `raw()`. Parse errors carry a byte offset, line, and column. A short pool leaves its cursor in place. Duplicate keys and table redefinitions found while linking nodes can consume the preallocated node arena.

`toml::serialize(mut p, doc)` writes deterministic TOML in insertion order with quoted keys and inline nested tables. `serialized_len(doc)` measures the result. For a reusable buffer, construct `toml::writer(mut p, capacity)`, call `write_document(doc)`, then `finish(mut p)`. Call `clear()` before writing another document.

### SipHash and BLAKE3

`hash::siphash24(key0, key1, data)` takes two 64-bit key words and returns a 64-bit tag. `hash::blake3(mut p, data)` and `hash::blake3_keyed(mut p, key, data)` return a 32-byte digest. Keyed BLAKE3 requires a 32-byte key. For a stream, create a state with `hash::blake3_init(mut p)` or `hash::blake3_init_keyed(mut p, key)`, call `update(data)` for each chunk, then consume the state with `finish(mut p)`. Updates use fixed workspace independent of chunk size.

## Compression

`compress::compress(mut p, format, data)` writes one compressed result. `compress::decompress(mut p, format, data, max_output_bytes)` validates the stream and its output bound before committing the result to the destination pool. Choose `Lz4Block`, `Lz4Frame`, `Deflate`, `Zlib`, `Gzip`, `Zstd`, or `Brotli`. Failures distinguish `InvalidData`, `ChecksumMismatch`, `OutputLimitExceeded`, `CompressPoolFull`, `Unsupported`, and `StateError`.

`encoder(mut p, format, max_input_bytes)` and `decoder(mut p, format, max_input_bytes, max_output_bytes)` create linear streaming handles. Both accept `update(chunk)` or `io::Write`. Use `io::Read` to drain available output while the stream is open. An empty queue reports `WouldBlock`. `finish(mut dest)` checks the final trailer and returns the remaining output. `into_reader(mut dest)` returns an `io::BytesCursor` over that remainder. A decoder can report a checksum failure after earlier blocks have been read. `close()` discards a stream, and leaving its pool releases the handle.

The pure framed codecs queue up to 64 KiB by default. `encoder_buffered` and `decoder_buffered` accept a final queue capacity for applications with different chunk sizes. A chunk that exceeds the free queue space can be retried after a read or split into smaller chunks. Updates return the input byte count accepted. The LZ4 frame decoder can accept a prefix of a large update while completing its current block and retains at most one wire block plus its framing bytes. Raw LZ4 has an external block boundary and buffers the block until finish. The frame encoder emits one complete LZ4 frame for each nonempty update. The Zstandard encoder emits successive frames for 128 KiB chunks. [Target capabilities](spec-v0.3.md)

## TAR and ZIP archives

`std::archive` reads POSIX ustar archives with per-entry PAX `path`, `linkpath`, and decimal `size` overrides. Construct `tar_reader(move source, limits)` over an `io::Read` stream or an `io::cursor(bytes)`. Each `next_entry(mut p)` reads one entry into the caller's pool and returns `None` after the two end blocks. To write, pass an `io::Write` sink to `tar_writer`, call `append(mut p, entry)` for each entry, and recover the sink with `finish_tar(mut p)`. Use `compress_tar` or `decompress_tar` with `TarGzip` or `TarZstd` for compressed TAR. Decompression takes a separate byte limit for the whole TAR stream, including its headers and padding.

`zip_reader(bytes, limits)` locates the central directory of a single-disk classic ZIP. `zip_from_seek(mut p, mut source, limits, max_archive_bytes)` buffers a seekable source up to the supplied bound. Each `next_zip_entry(mut p)` checks the local header, payload size, and CRC-32. Stored entries borrow their input bytes. Deflated entries expand into the caller's pool. To create a ZIP, give `zip_writer(move buffer)` a destination with room for the central directory, call `append_zip(mut p, name, data, Stored)` or use `Deflated`, then take the written prefix with `finish_zip()`.

Both readers take `Limits { max_entry_bytes, max_total_bytes, max_entries }`. TAR additionally bounds each PAX header to 1 MiB. `extract_to_dir(mut p, format, data, root, limits)` needs `FS` and creates a fresh destination under a caller-controlled parent directory. It creates regular files exclusively, accepts directories, and rejects link and special-file entries. Names must be relative UTF-8 paths with slash separators. A parent component, NUL, backslash, or colon produces `UnsafePath`. On failure extraction attempts to remove the newly created tree.

## Streaming SHA-256

Use `crypto::sha256_init(mut p)` to start a stream. It reserves the 32-byte digest in the caller's pool (48 bytes including buffer metadata). Pass each binary chunk to `sha256_update` in order. Updates use fixed-size state, so the caller can immediately refill or release each input buffer. Finalizing an empty stream produces the standard SHA-256 digest of the empty message. [Crypto API](../std/crypto.tr)

```trout
use std::crypto

fn hash_parts(mut p: @stack, first: Bytes, second: Bytes) -> Result[Bytes, crypto::Sha256Error] @p ! Alloc(p) {
    let mut state = crypto::sha256_init(mut p)?
    let _ = crypto::sha256_update(mut state, first)?
    let _ = crypto::sha256_update(mut state, second)?
    crypto::sha256_finalize(move state)
}
```

`sha256_update` returns `Ok(true)` for an accepted chunk, including an empty one. An update that would take the total above 2⁶¹ − 1 bytes returns `Sha256InputTooLong` before absorbing the chunk. `sha256_finalize(move state)` consumes the stream and returns the binary digest in the original pool. Independent streams can be updated in any order. Exiting the pool releases unfinished streams. An undersized pool at initialization returns `Sha256PoolFull`, and a runtime handle failure returns `Sha256StateError`. [FIPS 180-4](https://doi.org/10.6028/NIST.FIPS.180-4) · [Test vectors](../crates/trout-cli/tests/fixtures/crypto/sha256_stream.tr)

## Message authentication and key derivation

`std::crypto` accepts binary `Bytes` for keys, messages, salt and context. The functions that return bytes allocate their result in the caller's pool and require `! Alloc(p)`. Verification returns a boolean and requires no effects. [Crypto API](../std/crypto.tr)

| Function | Result |
| --- | --- |
| `hmac_sha256(mut p, key, message)` | The full 32-byte HMAC-SHA-256 tag. |
| `hmac_sha256_verify(key, message, tag)` | `true` for a valid 32-byte tag. The provider compares full-length tags in constant time. All other lengths return `false`. |
| `hkdf_sha256(mut p, salt, ikm, info, length)` | Extracts from input key material `ikm` and expands to exactly `length` bytes. Only the final output occupies the caller's pool. |
| `hkdf_sha256_extract(mut p, salt, ikm)` | The 32-byte pseudorandom key (PRK) for use with Expand. |
| `hkdf_sha256_expand(mut p, prk, info, length)` | Derives output from an existing PRK of at least 32 bytes. Use distinct `info` values for independent purposes. |

For HKDF, an empty salt selects the RFC 5869 default. The context `info` may also be empty. Output lengths from 0 through 8,160 bytes are valid. A length outside that range returns `InvalidOutputLength`. A short PRK returns `InvalidPrkLength`. Both checks precede allocation. [RFC 5869](https://www.rfc-editor.org/rfc/rfc5869)

The allocating functions return `Result[Bytes, crypto::KeyedCryptoError]`. An exhausted pool returns `CryptoPoolFull`. A provider failure returns `CryptoProviderError`. The caller owns the input buffers and derived keys. Each call releases its temporary provider state on return. [Crypto API](../std/crypto.tr) · [Test vectors and boundary cases](../crates/trout-cli/tests/fixtures/crypto/sha256.tr)

## Authenticated encryption

`std::crypto` implements RFC 8439 ChaCha20-Poly1305 and NIST SP 800-38D AES-256-GCM. All operations take binary `Bytes`, require `! Alloc(p)`, and return `Result[Bytes, crypto::AeadError]`. The destination pool owns the result, so it can outlive temporary inputs. [Crypto API](../std/crypto.tr)

| Function | Result |
| --- | --- |
| `chacha20_poly1305_seal(mut p, key, nonce, aad, plaintext)` | Encrypts the plaintext with ChaCha20-Poly1305 and appends the full 16-byte authentication tag. An empty plaintext produces a 16-byte record. |
| `chacha20_poly1305_open(mut p, key, nonce, aad, sealed)` | Verifies and opens a ChaCha20-Poly1305 record. A failed call leaves the destination pool capacity intact. |
| `aes256_gcm_seal(mut p, key, nonce, aad, plaintext)` | Encrypts the plaintext with AES-256-GCM and appends the full 16-byte tag (up to 68,719,476,704 bytes per NIST SP 800-38D). |
| `aes256_gcm_open(mut p, key, nonce, aad, sealed)` | Verifies and opens an AES-256-GCM record without consuming destination pool capacity on failure. |

Supply a 32-byte key and a 12-byte nonce. **Every seal under the same key needs a unique nonce.** For example, assign each sender a distinct four-byte prefix and append an eight-byte counter that persists across restarts. Change keys before the counter wraps or if its value is lost. Transmit or derive the nonce separately. Both peers must supply identical associated data (`aad`), which is authenticated and stays outside the record. The plaintext and associated data can each be empty. [RFC 8439 §2.8](https://www.rfc-editor.org/rfc/rfc8439#section-2.8)

An incorrect key or nonce length returns `InvalidKeyLength` or `InvalidNonceLength`. A record shorter than its tag or a failed tag check returns `AuthenticationFailed`. Both operations reserve output space before calling the provider and return `AeadPoolFull` if the destination pool is too small. A provider resource failure returns `AeadProviderError`. [ChaCha20-Poly1305 vectors](../crates/trout-cli/tests/fixtures/crypto/chacha20_poly1305.tr) · [AES-256-GCM vectors](../crates/trout-cli/tests/fixtures/crypto/aes256_gcm.tr)

## SHA-384, SHA-512, Argon2id, signatures, key agreement, and SecretBytes

`std::crypto` also provides streaming SHA-384 and SHA-512, HMAC-SHA-384/512, HKDF-SHA-512, Argon2id password hashing, pool-owned linear signing and key-agreement handles, and auto-zeroizing secret buffers:

| Area | APIs |
| --- | --- |
| Streaming SHA-384 & MAC | `Sha384 @p` (`sha384_init`, `sha384_update`, `sha384_finalize`), `hmac_sha384`, constant-time `hmac_sha384_verify` (48-byte digest/tag). |
| Streaming SHA-512 & MAC/KDF | `Sha512 @p` (`sha512_init`, `sha512_update`, `sha512_finalize`), `hmac_sha512`, `hmac_sha512_verify`, `hkdf_sha512_extract`, `hkdf_sha512_expand`, `hkdf_sha512` (output up to 16,320 bytes). |
| Password hashing (RFC 9106) | `argon2id_hash(mut p, password, salt, memory_kib, iterations, parallelism, output_len)` with validated parameter minimums (`memory_kib >= 8 * parallelism`, `iterations >= 1`, `parallelism >= 1`, `salt.len >= 8`, `4 <= output_len <= 1024`). |
| Ed25519 signatures (RFC 8032) | Linear `Ed25519SigningKey @p` (`ed25519_generate` requiring `! Rand`, `ed25519_from_seed`, `ed25519_public_key`, `ed25519_sign`, `ed25519_close`) and strict `ed25519_verify(public_key, message, signature)`. |
| ECDSA P-256 & P-384 (FIPS 186-4 / RFC 6979) | Linear `EcdsaP256SigningKey @p` and `EcdsaP384SigningKey @p` (`ecdsa_p{256,384}_generate` requiring `! Rand`, `from_bytes`, `public_key` exporting uncompressed SEC1 `0x04 \|\| x \|\| y`, deterministic RFC 6979 `sign` in raw fixed-width `r \|\| s` JWS format, `close`) and `ecdsa_p{256,384}_verify` accepting uncompressed or compressed SEC1 public keys. |
| Post-quantum ML-DSA (FIPS 204) | Linear `MlDsa65SigningKey @p` and `MlDsa87SigningKey @p` (`ml_dsa{65,87}_generate` requiring `! Rand`, `from_seed`, `public_key`, `sign`, `close`, and `verify`). |
| X25519 key agreement (RFC 7748) | Linear `X25519SecretKey @p` (`x25519_generate` requiring `! Rand`, `x25519_from_bytes`, `x25519_public_key`, `x25519_diffie_hellman` rejecting low-order all-zero shared secrets with `LowOrderPoint`, `x25519_close`). |
| Auto-zeroizing secrets | Linear `SecretBytes @p` (`secret_from_bytes`, `secret_take_bytes` which scrubs the source buffer via `bytes::zeroize`, `secret_generate` requiring `! Rand`, `secret_len`, constant-time `secret_eq`, `secret_expose`, `secret_close`). |

All linear handles wipe their backing key or secret material on explicit close, lexical pool exit, or async scope cancellation. Live key and secret generators require `! Rand` and return `KeyEntropyUnavailable` / `SecretEntropyUnavailable` in `@sim_test` and freestanding Wasm; deterministic `from_seed` / `from_bytes` / signing / verification / AEAD / SHA-384 / SHA-512 / Argon2id work identically across native and Wasm targets without recording key material into simulator traces.

### Hardened JWT, JWS, and JWKS (`std::jwt`)

`std::jwt` implements RFC 7519 JWT, RFC 7515 / RFC 8037 JWS, and RFC 7517 JWKS supporting **`HS256`**, **`HS384`**, **`HS512`**, **`EdDSA` (Ed25519)**, **`ES256` (P-256)**, and **`ES384` (P-384)** over caller-owned pools (`@p ! Alloc(p)`). [JWT API](../std/jwt.tr)

- **Hardened by construction:** unconditionally rejects `alg: "none"` (case-insensitively), missing/unknown algorithms, duplicate header/registered claim keys, unsupported `crit` extensions, and non-canonical or padded base64url. Verification requires an explicit caller-pinned `VerifyingKey` enum (`Hs256`, `Hs384`, `Hs512`, `Ed25519`, `Es256`, `Es384`) so untrusted headers can never switch algorithms or confuse an asymmetric public key with an HMAC secret. Signatures are verified in constant time (HMAC) or strictly (asymmetric) before decoding payload claims.
- **Signing & verification:** construct headers with `header(alg)` or `header_with_kid(alg, kid)` and sign with `sign_hs256/384/512`, `sign_eddsa`, `sign_es256`, or `sign_es384` (plus raw binary-payload `jws_sign_*` / `jws_verify`). Inspect headers prior to key lookup with `decode_header(mut p, token)`. Verify deterministically with `verify(mut p, token, key, validation, now_unix)` (pure for `@sim_test`) or read the UTC clock with `verify_now(mut p, token, key, validation)` (`! Clock, Alloc(p)`).
- **Claims & validation:** `default_validation()` sets `require_exp: true`, `validate_nbf: true`, `leeway_secs: 0`, and `max_token_bytes: 16384`, with optional `expected_iss`, `expected_aud`, and `expected_sub`. `VerifiedToken` exposes registered claims (`iss`, `sub`, `aud`, `has_aud`, `exp`, `nbf`, `iat`, `jti`), `header()`, and raw `json::Value` access (`claims()`, `claim(name)`) for custom claims.
- **JWKS (RFC 7517):** `parse_jwks(mut p, json_text)`, `parse_jwk(mut p, json_text)`, and `find_jwk_by_kid(jwks, kid)` decode `OKP` (Ed25519), `EC` (P-256 / P-384), and `oct` keys while skipping unsupported key types (such as RSA) and rejecting `alg: "none"`, `use: "enc"`, or mismatched key/algorithm combinations in `jwk_to_verifying_key` / `jwk_verifying_key`.

## Secure randomness and TLS

`crypto::secure_fill(mut dest)` requires `! Rand` and returns `Ok(true)` once it has filled every byte. It uses the OS cryptographic random source on Linux and macOS, and the host's `random_get` on WASI Preview 1. If entropy is unavailable, it clears the entire destination and returns `Err(crypto::EntropyUnavailable)`. Simulation and freestanding Wasm always take this error path. Use `std::rand` for seeded, replayable randomness. [Crypto API](../std/crypto.tr)

`tls::connect(mut p, addr, server_name, timeout_ms)` opens an authenticated TLS 1.3 client stream on native targets. Pass a numeric socket address such as `"127.0.0.1:443"` and the DNS name or IP address expected on the certificate. The client validates the certificate chain, name and validity period using the host wall clock. It sends SNI for DNS names. Platform trust roots are the default. Reading them requires `FS` and `Env`, since the host can select a CA file or directory with `SSL_CERT_FILE` or `SSL_CERT_DIR`. [TLS API](../std/tls.tr)

```trout
use std::tls

fn send_bytes(addr: Str, server_name: Str, payload: Bytes) -> Result[i64, tls::TlsError] ! Async, Net, Rand, Clock, FS, Env {
    pool p = StackPool::fixed(256)
    let mut stream = tls::connect(mut p, addr, server_name, 5000).await?
    let sent = tls::send_all(mut stream, payload, 5000).await?
    let _ = tls::close(move stream, 5000).await?
    Ok(sent)
}
```

| Operation | Behavior |
| --- | --- |
| `connect_with_policy(mut p, addr, server_name, policy, timeout_ms)` | Uses platform roots. The default `tls::PreferHybrid` offers X25519MLKEM768 first and accepts classical TLS 1.3 groups. `tls::RequireHybrid` offers only X25519MLKEM768 and returns an error if the peer cannot negotiate it. |
| `connect_with_root(mut p, addr, server_name, root_der, policy, timeout_ms)` | Trusts only the supplied DER-encoded CA certificate. This form requires `Async, Net, Rand, Clock, Alloc(p)`. It also verifies the name and certificate validity. |
| `negotiated_group(stream)` | Returns the IANA NamedGroup identifier. X25519MLKEM768 is `4588` and classical X25519 is `29`. Hybrid exchange protects session key establishment. Certificates authenticate the peers. |
| `send(mut stream, data, timeout_ms)` and `send_all(mut stream, data, timeout_ms)` | Return a byte count. `send` can make a partial write. `send_all` applies the timeout to each underlying transfer. |
| `receive(mut stream, mut dest, timeout_ms)` | Returns the authenticated byte count. For a nonempty buffer, zero means the peer sent TLS `close_notify`. A truncated connection returns an error. |
| `close(move stream, timeout_ms)` | Sends `close_notify` and releases the socket. The pool also releases outstanding handles on scope exit. |

The TCP connection and TLS handshake share one deadline after trust configuration. A failed or cancelled pending handshake or record transfer releases the underlying connection. The client authenticates the server before returning its stream. In simulation and on either Wasm target, a connection attempt returns `Err(tls::Unavailable)`. [Runtime capabilities](spec-v0.3.md#runtime-capabilities)

### TLS servers

`tls::listen_from_files` loads the server identity once and checks that the private key matches the leaf certificate before binding a numeric address. Pass the leaf certificate first in a PEM chain, followed by its intermediates, or supply one DER certificate. The private key can be unencrypted PKCS#8, PKCS#1 RSA, or SEC1 EC, encoded as PEM or DER. Missing files return `tls::Failed`. Malformed credentials and mismatched keys return `tls::InvalidConfiguration`. The certificate authenticates the server to its clients.

```trout
use std::tls

fn serve_once(addr: Str, cert_path: Str, key_path: Str, reply: Bytes) -> Result[i64, tls::TlsError] ! Async, Net, Rand, Clock, FS {
    pool p = StackPool::fixed(256)
    let mut listener = tls::listen_from_files(mut p, addr, cert_path, key_path, tls::RequireHybrid)?
    let mut stream = tls::accept(mut p, mut listener, 5000).await?
    let _ = tls::close_listener(move listener)
    let sent = tls::send_all(mut stream, reply, 5000).await?
    let _ = tls::close(move stream, 5000).await?
    Ok(sent)
}
```

Use `tls::listen(mut p, addr, chain, key)` for credentials already in `Bytes`. It defaults to `tls::PreferHybrid`. Use `listen_with_policy(mut p, addr, chain, key, policy)` to choose either policy. Both memory forms require `Net, Rand, Alloc(p)`. The file form also requires `FS` and keeps the key file contents in the native runtime. For memory inputs, callers retain their buffers and can clear the private key bytes once the listener opens.

`tls::accept` borrows the listener and returns a pool-owned `TlsStream` after the handshake. One timeout covers waiting for TCP and completing TLS. A timeout, rejected handshake, or cancelled accept releases the pending connection. The caller can accept another client on the same listener. For concurrent servers that want to bound and progress handshakes inside per-connection tasks without stalling the accept loop, `tls::accept_raw(mut p, mut listener, timeout_ms)` accepts the TCP connection and constructs an unhandshaked `TlsStream`, and `tls::handshake(mut stream, timeout_ms)` (or `stream.handshake(timeout_ms)`) runs TLS 1.3 negotiation, mTLS client-certificate checks, and SPIFFE authorization independently with its own deadline. With port zero, `tls::listener_addr(listener, mut dest)` writes the bound address and returns its byte count. Closing the listener leaves established streams usable. Both endpoints can inspect the negotiated group. In simulation and on Wasm, listener creation returns `tls::Unavailable` before reading credentials. [Server API](../std/tls.tr) · [End-to-end example](../crates/trout-cli/tests/fixtures/tls/server.tr)

### Mutual TLS

Use `listen_mutual` when every client must present a certificate. The listener trusts the client CAs you supply. During `accept`, rustls verifies the client chain, validity, client-authentication usage, and proof of possession of the private key. A missing or rejected certificate returns `Err(tls::CertificateRejected)` before the application receives a stream. The listener remains available for the next connection.

On the server, load the server identity and the CAs authorized to issue client certificates.

```trout
let mut listener = tls::listen_mutual_from_files(mut p, "127.0.0.1:8443", "server-chain.pem", "server-key.pem", "client-ca.pem", tls::RequireHybrid)?
let mut stream = tls::accept(mut p, mut listener, 5000).await?
```

On the client, supply the CA for the server and the client's own identity. The client verifies the expected server name and presents its chain when the server requests it.

```trout
let mut stream = tls::connect_mutual_from_files(mut p, "127.0.0.1:8443", "localhost", "server-ca.pem", "client-chain.pem", "client-key.pem", tls::RequireHybrid, 5000).await?
```

For credentials in memory, use `connect_mutual(mut p, addr, server_name, server_ca, client_chain, client_key, policy, timeout_ms)` and `listen_mutual(mut p, addr, server_chain, server_key, client_ca, policy)`. Both accept one DER trust anchor or a PEM bundle. Certificate chains and private keys use the same formats as `listen`. Both hybrid policies are available. Memory inputs require the same effects as `connect_with_root` and `listen_with_policy` respectively. The file forms also require `FS`.

In TLS 1.3 the client can finish its side of the handshake before the server verifies the client certificate. A certificate rejection alert can therefore surface on the client's first read. An application response confirms that the server accepted the client. [Trout-to-Trout tests](../crates/trout-cli/tests/tls/mutual.rs)

### Identifying an authenticated peer

After `accept` or `connect`, `tls::peer_identity(mut p, stream)` copies the remote identity into `p`. It requires `Net, Alloc(p)`. A mutual TLS server gets `Some(PeerIdentity)` for its authenticated client. A server that did not request a client certificate gets `None`. On the client, the identity belongs to the server.

`peer.certificates` contains the DER leaf at index zero followed by the intermediates WebPKI selected on the path to the configured trust anchor. The local trust anchor and any extra certificates supplied by the peer are excluded. `peer.subject_alt_names` preserves the order and type of the names in the leaf. A verified leaf without a SAN extension has an empty slice, even if it has a common name.

`DnsName`, `Email`, and `Uri` retain the certificate's text. `IpAddress` contains a formatted IPv4 or IPv6 address, `RegisteredId` contains a dotted OID, and `Other` contains the complete DER GeneralName. The snapshot stays usable after closing the stream for the lifetime of its pool. An undersized pool returns `tls::TlsPoolFull` and leaves the stream usable. [Peer identity API](../std/tls.tr) · [Hybrid mutual TLS tests](../crates/trout-cli/tests/tls/peer.rs)

### Requiring a client SPIFFE URI

Set `tls::RequireSpiffeUri(uri)` for one client identity or `tls::RequireAnySpiffeUri(uris)` for a `Slice[Str]` of allowed identities. Supply the client CAs authorized to issue those identities. Each `accept` verifies the client certificate and requires an exact, case-sensitive match between a URI SAN in the leaf and one of the configured URIs before returning a stream.

```trout
use std::tls

fn worker_listener(mut p: @stack, addr: Str) -> Result[tls::TlsListener, tls::TlsError] @p ! Net, Rand, FS, Alloc(p) {
    let workers: Slice[Str] = ["spiffe://trout.test/workers/one", "spiffe://trout.test/workers/two"]
    tls::listen_mutual_authorized_from_files(mut p, addr, "server-chain.pem", "server-key.pem", "workers-ca.pem", tls::RequireAnySpiffeUri(workers), tls::RequireHybrid)
}
```

For credentials in memory, use `listen_mutual_authorized(mut p, addr, server_chain, server_key, client_ca, authorization, policy)`. The listener copies the allowlist during construction. Duplicate IDs count once. An empty list or any malformed entry returns `tls::InvalidConfiguration` before binding. A configured ID uses the lowercase `spiffe://` scheme, a lowercase trust domain, and an optional path. Wildcards, percent escapes, relative path segments, queries, and fragments are invalid. [SPIFFE ID syntax](https://github.com/spiffe/spiffe/blob/main/standards/SPIFFE-ID.md)

A trusted client whose leaf has only unlisted URIs or no URI SAN receives the TLS alert `access_denied`. The server's `accept` returns `Err(tls::AuthorizationDenied)` and can accept the next client. The Trout client can observe `AuthorizationDenied` during `connect` or on its first read. A missing or untrusted certificate yields `CertificateRejected`. The existing `listen_mutual` constructors use `tls::AnyTrustedClient`. [Trout-to-Trout authorization tests](../crates/trout-cli/tests/tls/mutual.rs)

## Paths, programs, and system interfaces

| Module | Operations and ownership |
| --- | --- |
| `std::path` | Lexical slash-separated paths. `basename`, `parent`, `stem`, `ext`, and `is_abs` inspect existing text. `join(mut p, a, b)` uses an absolute `b` as the whole result. `normalize(mut p, path)` handles repeated separators, `.`, and `..`. Leading relative `..` survives and an absolute path stops at its root. |
| `std::cli` | `parse(mut p, argv)` expects the program name at index zero. `parse_known` takes separate lists of switch and valued-option spellings and accepts negative integer values. `--` ends option parsing. Inspect `program_name`, `positionals`, `has_flag`, `option_str`, and `option_i64`. Repeated options resolve to their last occurrence. `parse_env` reads the process arguments with `! Env`. |
| `std::io` | Defines `ErrorKind` (OS and runtime failures, invalid text and over-long lines), `IoError::kind()`, `SeekFrom`, and composable `Read`, `Write`, and `Seek` specs. `Stdin`, `Stdout`, `Stderr`, `BytesCursor` (`cursor` / `write_cursor`), and `fs::File` implement these specs. Generic `BufReader[R]` (`buf_reader`, `next_byte`, `read`, `read_line`, `read_line_into`, `into_inner`), `BufWriter[W]` (`buf_writer`, `put`, `write`, `write_all`, `write_str`, `write_line`, `flush`, `into_inner`), and `copy[R, W]` propagate the concrete stream's static effects (`! IO` for stdio, `! FS` for files, pure for `BytesCursor`). `is_tty_stdin()`, `is_tty_stdout()`, and `is_tty_stderr()` probe the corresponding stream with `! IO`. `stdin(mut p, limit)` and `stdin_text` read to the end of standard input or to `limit` bytes, so use `reader` or `stdin_stream()` for interactive input. `read_line` returns `Kind(LineTooLong)` or `Kind(InvalidData)` after consuming the whole line, so the next call starts at the next line. Any other error except `IoPoolFull` came from the device, and repeating the call may not help. Child pipes implement the same stream specs with `! Process`. |
| `std::env` | `arg_count`, `args(mut p, max_bytes_per_arg)`, `var(mut p, key, limit)`, and `current_dir(mut p, limit)` read the process environment with `! Env`. `vars(mut p, max_bytes)` returns a pool-owned slice of UTF-8 key/value pairs. Its byte limit includes two delimiters per pair. `set_var` and `remove_var` update the environment seen by Trout and inherited by its children. `current_exe`, `temp_dir`, and `home_dir` take a destination pool and a byte limit. `set_current_dir(path)` changes the working directory with `! Env, FS`. The pure `exit_code` preserves statuses from 0 to 255 and maps other values to 1. |
| `std::fs` | `open`, `create`, `open_append`, and `open_with(mut p, path, OpenOptions)` (supporting `read`, `write`, `append`, `create`, `create_new`, `truncate`) attach a linear `File` to a pool. `File` implements `io::Read`, `io::Write`, and `io::Seek`, and exposes `tell`, cursor-preserving `read_at` / `write_at`, `sync_all`, `sync_data`, `set_len`, `metadata`, and `close` (free functions `fs::seek`, `fs::tell`, `fs::read_at`, `fs::write_at`, `fs::sync_all`, `fs::sync_data`, `fs::set_len`, `fs::file_metadata`, and `fs::close` are also exported). Path/link/bulk ops include `path_exists`, `is_file`, `is_dir`, `is_symlink`, `metadata` (`stat`), `symlink_metadata` (`lstat`), `symlink`, `hard_link`, `read_link`, `canonicalize`, `create_dir`, `create_dir_all`, `remove_file`, `remove_dir`, `remove_dir_all`, `rename`, `copy_file`, `read_file`, `write_file`, `append_file`, `read_to_str`, `write_str_file`, and `read_dir`. For bounded streaming directory iteration, `open_dir(mut p, path)` returns a pool-owned linear `Dir` whose `next_entry(mut p, max_name_bytes)` yields `Option[DirEntry]` (`name: Str`, `file_type: FileType`) and closes via `close_dir(move dir)` / `dir.close()` or automatically on pool exit. `FsError` preserves granular failure modes (`NotFound`, `PermissionDenied`, `AlreadyExists`, `IsADirectory`, `NotADirectory`, `NotEmpty`, `InvalidInput`, `InvalidData`, `Unsupported`, `FsPoolFull`) and exposes `.kind() -> io::ErrorKind`. |
| `std::net` | Typed `Ipv4Addr`, `Ipv6Addr`, `IpAddr` (`IpV4`/`IpV6`), and `SocketAddr` (`SocketV4`/`SocketV6` with `scope_id: u32`) support RFC 4291 parsing, RFC 5952 canonical compression, IPv4-mapped IPv6 conversion, classification predicates (`is_loopback`, `is_unspecified`, `is_private`, `is_link_local`, `is_unique_local`, `is_multicast`), and RFC 6874 `%zone_id` resolution (`resolve_scope_id`, `parse_socket_addr`). Async DNS (`resolve(mut p, host, port, timeout_ms)`) returns AAAA/A `Slice[SocketAddr]` on native hosts and supports deterministic `@sim_test` mocks (`sim_dns_set`, `sim_dns_add`, `sim_dns_clear`, `sim_dns_timeout`). TCP `listen`, `listen_with`, `listen_addr`, `listen_addr_with`, `connect`, `connect_addr`, and `accept` produce pool-owned handles; `ListenOptions` configures `IPV6_V6ONLY` (dual-stack `[::]:port`) and `SO_REUSEADDR` before bind. `TcpStream` exposes `local_addr`, `peer_addr`, `local_socket_addr`, `peer_socket_addr`, `shutdown(ShutdownMode)`, `set_nodelay`, `peek`, `send_all`, `send_text`, `receive_exact`, and peek-buffered `read_until` (preserving trailing bytes without 1-byte-per-syscall overhead). `UdpSocket` adds `udp_bind_with`, `udp_bind_addr`, `udp_bind_addr_with`, `send_to_addr`, `local_socket_addr`, and `sender_socket_addr`; `TlsStream` adds `local_addr`, `peer_addr`, and `set_nodelay`. `NetError` distinguishes `TimedOut`, `ConnectionRefused`, `ConnectionReset`, `BrokenPipe`, `AddrInUse`, `AddrNotAvailable`, `PermissionDenied`, `InvalidInput`, `Unsupported`, and `NetPoolFull`, and exposes `.kind() -> io::ErrorKind`. |
| `std::process` | `command(program)` starts a reusable builder. `arg`, `args`, `env`, and `env_remove` take a destination pool and return a checked builder. `env_clear`, `current_dir`, and the three stream setters return a builder directly. `spawn(mut p, cmd)` returns a linear child. Use `id`, `try_wait`, `wait`, and `kill` on it, and take each piped stream once with `stdin`, `stdout`, or `stderr`. `process::id()` reports the current process ID and `exit(code)` uses `env::exit_code`. |
| `std::signal` | `listen(sig)` registers interest in `Interrupt`, `Terminate`, or `Hangup` before announcing readiness. `wait(sig).await` also registers on first use, consumes a pending notification, and suspends an async task while waiting. |
| `std::clock` | `now()`, `now_ms()`, and `now_ns()` read monotonic time with `! Clock`. Checked duration constructors accept seconds, milliseconds, microseconds, or nanoseconds. `as_secs`, `as_millis`, `as_micros`, `as_nanos`, and `subsec_nanos` expose the chosen units. `elapsed`, `checked_add`, and `saturating_sub` preserve sub-millisecond precision. `sleep`, `sleep_ms`, and `sleep_ns` require `! Async, Clock`. |
| `std::time` | `system_now()` reads UTC Unix seconds and fractional nanoseconds. `duration_since`, `checked_add`, and `checked_sub` provide checked arithmetic. `date`, `is_leap_year`, `days_in_month`, `weekday`, `days_from_civil`, and `civil_from_days` implement the proleptic Gregorian calendar. Convert between civil fields and epoch time with `from_unix_utc` and `to_unix`. `parse_rfc3339` accepts an explicit offset or Z. `format_rfc3339(mut p, dt)` produces pool-owned text. |
| `std::rand` | `fill`, `next_u64`, `next_bool`, `below`, `range_i64`, and in-place `shuffle` use `! Rand`. Outside simulation, Linux and macOS read OS entropy. An `@sim_test` produces repeatable bytes from its seed. The upper bound in `below` and `range_i64` is exclusive. |
| `std::testing` | In an `@sim_test` with `! Rand`, `check_i64` and `check_pair_i64` run predicates over inclusive ranges. Results report cases run, original failing inputs, and shrunk counterexamples. `check_bytes` reuses a pool-backed buffer across cases and returns whether all cases passed. |

Use `fs::temp_file(mut p, dir, prefix)` for an exclusively created, pool-owned temporary file. It implements `Read`, `Write` and `Seek`. `path()` borrows its name. `persist(target)` consumes the handle and atomically renames the file. `discard()` or pool exit removes a temporary name. `write_atomic(mut p, path, data)` creates a temporary in the target directory, writes and syncs the complete contents, closes the handle, and renames over the destination. On Unix, `persist` and `write_atomic` keep the permission bits of a file they replace. A new file can be read and written only by its owner. If the destination is a symbolic link, both return `Unsupported`, because a rename would replace the link and leave its target unchanged. Pass the result of `canonicalize` to write the target. These operations also work inside live WASI Preview 1 preopened directories. On native Unix, the containing directories are also synced. A directory-sync error can occur after the replacement becomes visible.

`walk_dir(mut p, root, opts)` returns pool-owned entries in breadth-first order with siblings sorted by path. `WalkOptions` bounds depth, entry count, and path bytes. `NoFollow` lists symlinks as entries. `FollowDirectoryLinks` descends into each reached directory once, including through aliases. Each `WalkEntry` carries its path, file type and depth. `path::with_file_name` and `with_extension` write into a destination pool. `strip_prefix` compares whole components and `next_component` advances a byte cursor over a borrowed path.

Native and WASI `@sim_test` cases use an isolated in-memory filesystem supporting `OpenOptions`, `seek`/`read_at`/`write_at`, `set_len`, `sync_all`/`sync_data`, `Metadata`, symlinks/hard links, `copy_file`, `remove_dir_all`, and streaming `Dir` iteration, alongside dual-stack virtual sockets and mockable DNS (`sim_dns_set`/`add`/`clear`/`timeout`). The runner repeats the body with a fresh simulator at the same seed and checks file contents, open/close order, and outstanding handles. Direct process-environment or stream access in a simulation requires a mock.

Process operations and signal registration require the `Process` effect and an explicit grant from the root project. For a package named `runner`, add this to the root `trout.toml`.

```toml
[capabilities]
runner = ["Process"]
```

A command receives its argument vector directly. Stream modes are `Inherit`, `Piped`, and `Null`. Use `cmd.status()` for an exit status or `cmd.output(mut p, max_output_bytes)` for an exit status and two byte views. Capture drains stdout and stderr together and returns `IoPoolFull` if their combined size exceeds the limit. `status()` inherits all three streams unless you set them. `output()` always pipes stdout and stderr, and gives the child an empty stdin unless you set it. For a program that reads the caller's input or terminal, such as `stty`, use `process::command("stty").stdin(process::Inherit).output(mut p, 256)`. A signaled child has status `128 + signal_number`. Leaving the owner's pool closes its pipes and kills and reaps a child that is still running.

A clock instant or duration stores whole milliseconds and a sub-millisecond remainder in two 64-bit fields. Existing `{ millis: n }` literals initialize the remainder to zero. Account for the additional word when sizing pools for arrays of these values.

RFC 3339 formatting accepts years 0000 through 9999 and offsets in whole minutes below 24 hours in magnitude. Output uses uppercase T and Z and the shortest exact fractional second. The formatter returns `Err(PoolFull)` for unrepresentable fields or insufficient pool space. Call `is_rfc3339(dt)` to distinguish these cases before allocating. Parsing preserves nanoseconds, accepts additional trailing fractional zeros, and rejects invalid dates. A civil leap second can be represented as `:60` at a UTC month boundary. Unix time conversion returns `None` for that second.

Outside simulation, native binaries use host files and sockets. WASI Preview 1 commands support standard streams and `std::fs` operations (`OpenOptions`, `seek`/`read_at`/`write_at`, `sync_all`/`sync_data`, `set_len`, `metadata`/`symlink_metadata`, hard links, `read_link`, `copy_file`, `remove_dir_all`, and streaming `Dir`) under directories the runner preopens (`symlink` and `canonicalize` return `FsError::Unsupported` under WASI Preview 1). A freestanding module sends `println` output to host callbacks and returns `FsError::Unsupported` for filesystem operations. Live TCP and UDP require a native target. The target capability table covers clocks, entropy and pool helpers as well. [Runtime capabilities](spec-v0.3.md#runtime-capabilities) · [WASI starter apps](../examples/wasm/#run-trout-as-a-wasi-command)

The audit tracks the client, server, and remaining application cryptography work. [TLS and cryptography audit](tls-crypto-audit.md)

## Path globs and semantic versions

`glob::compile(mut p, pattern)` produces a reusable matcher. `matches(path)` matches the whole path. Within a segment, `*` matches any number of Unicode scalars and `?` matches one. Bracket classes support ranges and negation, as in `[a-z]` and `[!0-9]`. A backslash quotes the next character. A whole `**` segment can match zero or more path segments, so `src/**/*.tr` includes `src/main.tr`. A compiled pattern takes time linear in the length of each path. `glob::walk(mut p, root, pattern, opts)` applies the pattern to names relative to `root` and returns the matching `fs::WalkEntry` values with their original paths. The supplied `fs::WalkOptions` govern traversal limits and symlinks.

`semver::parse(text)` validates a SemVer 2.0.0 version and borrows its components. `semver::compare(a, b)` and `slice::Ord` use SemVer precedence, including numeric prerelease identifiers of arbitrary length. Build metadata has no effect on precedence. `semver::matches(version, requirement)` accepts exact versions, inequalities, caret and tilde ranges, and comma-separated intersections such as `>=1.2.3, <2.0.0`. A prerelease requires a comparator with the same major, minor, and patch that explicitly includes a prerelease.

## Channels, timers, and workers

`channel::bounded[T](mut p, capacity)` reserves a fixed-size FIFO in the pool. Copies of the handle share the queue. An asynchronous `send` waits for a slot and `recv` waits for a message. For immediate attempts, `try_send` returns `Ok(false)` when full and `try_recv` returns `Err(Empty)` when empty. Closing wakes waiters. Receivers drain queued values before seeing `Ok(None)`, and senders receive `Err(Closed)`. Use `channel::oneshot[T](mut p)` for a single response. Message types can contain scalars and self-contained records, tuples, or variants. A text view must be a static literal. The checker rejects borrowed payloads and linear handles.

`clock::race` returns the first completed result. Use `clock::select` to distinguish `First` and `Second` results of different types. Both take deferred zero-argument callbacks. `clock::timeout(duration, work)` races work against a deadline. Inside an async scope, `s.race(a, b, ...)` accepts two or more spawned handles. Losing tasks acknowledge cancellation and release their resources before the caller resumes. `clock::interval(period)` preserves its schedule across late ticks.

`thread::scope(left, a, right, b)` joins two native workers and returns their results in argument order. Use `scope_into` for fixed-size record results. Pass worker inputs explicitly. Share state using `AtomicI64`, `AtomicU64`, `AtomicBool`, `Mutex[T]`, `RwLock[T]`, `Semaphore`, or `Barrier` allocated in an enclosing pool. Thread operations require `! Thread`. Simulated workers have deterministic turns at synchronization points. WASI and freestanding WebAssembly return `Unsupported`.

### Bounded dynamic task groups (`std::task`)

Inside `async scope(mut tasks) |s|`, `s.group(mut frames, capacity, worker)`, `s.group_with(mut frames, capacity, ctx, worker)`, `s.group_budgeted(mut frames, capacity, budget_bytes, worker)`, and `s.group_with_budget(mut frames, capacity, budget_bytes, ctx, worker)` create a linear `task::TaskGroup[In, Out, E] @p` backed by `capacity` disjoint stackless coroutine frames allocated once from `mut frames: @stack`. `capacity` must satisfy `1 <= capacity <= tasks.capacity` and `capacity <= task::MAX_GROUP_CAPACITY` (`65536`); use `task::checked_frame_bytes(capacity, bytes_per_slot)` and `task::checked_group_budget(capacity, frame_bytes, runtime_slot_bytes, shared_bytes)` for overflow-checked sizing. Failed group creation atomically rolls back `frames`.

- **Admission, permits, and budget enforcement:** Use `try_reserve()` / `reserve().await` to acquire a linear `task::Permit @p` (consumed by `spawn_reserved(move permit, input)` or released by `release_permit(move permit)`), or `try_spawn(input)` / `spawn(input).await` directly. Refused admission returns `input` intact inside `task::SpawnError[In]` (`SpawnFull`, `SpawnBudgetExceeded`, `SpawnDrainRequired`, `SpawnClosed`, `SpawnFailed`, `SpawnCancelled`), distinguishing insufficient byte budget (`BudgetExceeded` / `SpawnBudgetExceeded`) from a temporarily full group (`Full` / `SpawnFull`). `reserve().await` returns `Err(task::DrainRequired)` when all slots hold undrained completions so a single-owner producer/consumer never deadlocks.
- **Consumption, shutdown, and queries:** `try_next()`, `next().await`, and `next_timeout(timeout_ms).await` dequeue results in FIFO completion order and reclaim each slot and its reserved bytes after its value is consumed (`next_timeout` returns `Ok(None)` if the timeout elapses while tasks remain live). `close()` stops new admission while letting in-flight children finish, `cancel_all()` cancels active children and releases their handles, and `drain().await` drives remaining tasks to completion and returns either the number of drained `Ok` results or the first causal `Err`. `capacity()`, `live()`, `completed()`, `is_closed()`, and `is_failed()` inspect live group state, and `frame_bytes()`, `slot_bytes()`, `shared_bytes()`, `reserved_bytes()`, and `budget_bytes()` expose exact per-task and per-group byte accounting.
- **Ownership & connection handoff (`E0321`, `E0320`, `E0305`):** Context (`Ctx`), output (`Out`), and error (`E`) types must be pure by-value data without pools, views, channels, or linear handles. Task inputs (`In`) accept pure by-value data or a uniquely owned connection (`net::TcpStream`, `tls::TlsStream`, `net::UnixStream`) transferred with `move`. Borrowed views (`Str`, `Bytes`, `Slice`, `@p` structs, `[Str; N]`), scheduler-pinned resources (`TcpListener`, `TlsListener`, `UdpSocket`, `File`, `Channel`, pools), handles nested inside aggregates, disallowed generic specializations, and direct or nested outer closure captures are rejected with `E0321`; linear handle duplication reports `E0320`, and shared `@stack` pools report `E0305`. Listeners remain in the owning scope; workers allocate their own disjoint local pools. See [examples/runnable/dynamic_task_group.tr](../examples/runnable/dynamic_task_group.tr) and [docs/spec-v0.3.md](spec-v0.3.md#15-bounded-dynamic-task-groups-stdtask) for the full transfer matrix and 256-connection server sizing example.

### Persistent multithreaded executor (`std::task`)

For multi-core CPU workloads across dynamic task groups without spawning OS threads per task, `task::executor_start(mut p, task::ExecutorConfig { workers, queue_capacity })` (`! Thread`) creates a linear `task::Executor @p` with `1 <= workers <= task::MAX_EXECUTOR_WORKERS` (`256`) and `1 <= queue_capacity <= task::MAX_EXECUTOR_QUEUE` (`65536`) (`task::default_executor_config()` provides a safe 2-worker, 256-slot baseline). Worker threads are created lazily on first submission or `exec.warm_up()` with a fixed 2 MiB OS stack (`task::EXECUTOR_WORKER_STACK_BYTES`), rolling back partial initialization on OS spawn failure (`ExecSpawnFailed`), and `exec.shutdown()` stops admission, cancels queued work, and joins every worker before returning.

Inside `async scope(mut tasks) |s|`, `s.group_on`, `s.group_with_on`, `s.group_budgeted_on`, and `s.group_with_budget_on` attach a bounded task group to a borrowed `exec: task::Executor`. Executor workers run independently owned, non-suspending pure compute, local `StackPool` (`! Mem`), and `std::thread` sync-handle (`! Thread`) tasks with `CopiedValue` inputs/outputs/errors; sockets, files, channels, timers, and suspending async tasks stay on their owner scheduler thread (`E0321`). Queue saturation returns `SpawnFull(input)` without spawning threads, worker completions wake an idle owner reactor via `mio::Waker`/`Condvar`, `@sim_test` runs deterministically with 0 OS threads (`active_workers() == 0`), and WebAssembly targets return `Err(task::ExecUnsupported)`. See [examples/runnable/persistent_executor.tr](../examples/runnable/persistent_executor.tr) and [docs/spec-v0.3.md](spec-v0.3.md#17-opt-in-persistent-multithreaded-executor-stdtask).

### Cooperative execution budgets and yielding (`std::task`)

Single-threaded async tasks inside `async scope` and dynamic `TaskGroup`s enforce deterministic cooperative execution budgets so busy loops and immediately-ready channel/I/O producers cannot starve sibling tasks, timers, network readiness, or cancellation:

- **Explicit yield & configuration:** Call `task::yield_now()` (`! Async`) to voluntarily yield the current task to the FIFO tail of the ready queue while servicing siblings, timers, readiness, and cancellation. Inspect active settings with `task::coop_config()` (`! Async`), update validated bounds with `task::set_coop_config(task::CoopConfig { task_budget, max_consecutive_polls, reactor_cadence })` (`! Async`, returning `Err(task::CoopInvalidConfig)` without mutating settings when any field is `<= 0` or exceeds `MAX_COOP_BUDGET` = `1_048_576`, `MAX_CONSECUTIVE_POLLS` = `65_536`, or `MAX_REACTOR_CADENCE` = `65_536`; `task::default_coop_config()` provides `256` / `64` / `64`), or opt out explicitly via `task::disable_coop_budget()` (`! Async`, setting `task_budget == 0`).
- **Boundaries & determinism:** Budget checks are emitted only inside cooperative async tasks (zero checks in ordinary synchronous functions or `#234` persistent executor workers), inherit remaining budget across nested `! Async` calls and nested `async scope`s without granting fresh unlimited turns, preserve `#116` FIFO channel ordering and ordered first-ready `s.race` winners, and remain strictly deterministic under `@sim_test` (ignoring host `TROUT_COOP_BUDGET` env overrides). See [docs/spec-v0.3.md](spec-v0.3.md#18-cooperative-execution-budgets--starvation-prevention-stdtask).

### Bounded native blocking worker pool (`std::task`, `std::net`, `std::fs`)

Inherently blocking native host calls such as hostname DNS resolution (`net::resolve`) and async file reads (`fs::read_bytes_async(mut p, path, max_bytes, timeout_ms).await`, `! Async, FS, Alloc(p)`) are isolated behind a lazy, bounded native blocking worker pool separate from both the async scheduler thread and `#234` persistent compute executors:

- **Configuration & lifecycle (`std::task`):** Inspect or update pool bounds with `task::blocking_config()` and `task::set_blocking_config(task::BlockingConfig { max_workers, max_queue, max_owned_bytes, idle_timeout_ms })` (`! Async`; defaults `4` workers, `64` queued jobs, `16 MiB` owned bytes, `30_000 ms` idle teardown via `task::default_blocking_config()`). Saturated submissions reject immediately with `Err(task::BlockingQueueFull)` (`NetPoolFull`/`FsPoolFull` on `net`/`fs` adapters) without spawning overflow threads; payload budget rejections return `Err(task::BlockingBudgetExceeded)`. Call `task::blocking_shutdown(timeout_ms)` (`! Async`) for bounded teardown (returning the count of workers still detached in uninterruptible OS calls if `timeout_ms` elapses). Live gauges `blocking_active_workers()`, `blocking_queued()`, `blocking_inflight()`, `blocking_outstanding_bytes()`, `blocking_peak_workers()`, and `blocking_late_discards()` expose pool state.
- **Fast paths, ownership & determinism:** Numeric IP literals in `net::resolve` stay synchronous with zero threads spawned. Workers accept only owned values (never borrowing caller `StackPool`s, `&mut [u8]` buffers, or thread-local `FileTable` handles), wake the owning reactor via `WakeSink` on completion, cancel queued work before execution, and detach running uninterruptible OS calls to discard late results safely. Under `@sim_test`, seeded DNS (`net::sim_dns_*`), `fs::read_bytes_async`, and controlled blocking helpers run virtually with `0` OS threads; WebAssembly returns `Err(task::BlockingUnsupported)`. See [docs/spec-v0.3.md](spec-v0.3.md#19-bounded-native-blocking-worker-pool-stdtask-stdnet-stdfs).

### Retry and rate limiting

`retry::retry_async(policy, operation).await` numbers attempts from one and propagates the callback's effects. `BackoffPolicy` sets the attempt limit, initial delay, maximum delay, and maximum additive jitter in milliseconds. After a failure the delay doubles up to the cap. Jitter is sampled uniformly within the remaining headroom. Exhaustion returns the last operation error. Under `@sim_test`, both sleeps and random draws use the simulator.

`rate::token_bucket(capacity, period_ms)` starts full and refills one token per period. `allow()` consumes a token when available, `tokens_available()` inspects the balance, and `acquire().await` waits for a token. Use `rate::circuit_breaker(threshold, cooldown_ms)` to gate calls after consecutive failures. Check `allow()` before each call and report its outcome with `success()` or `failure()`. After cooldown, the breaker admits a single half-open probe. Success closes the breaker and failure starts a new cooldown.

## Metrics exposition

`metrics::counter(mut p)`, `gauge(mut p)`, and `histogram(mut p, bounds)` reserve storage at construction. Counters accumulate unsigned values, gauges hold signed values, and histograms record unsigned observations against strictly increasing inclusive upper bounds. Counter additions and histogram observations return `false` on overflow. Updates require no further pool allocations.

Use `atomic_counter`, `atomic_gauge`, or `atomic_histogram` to share handles between scoped workers with the `Thread` effect. Atomic histograms accept up to eight finite bounds plus the implicit infinity bucket. To scrape an atomic histogram, allocate a regular histogram with the same bounds and pass it to `snapshot(mut dst)` for a consistent set of counts and sum.

Pass a slice of `CounterValue(name, value)`, `GaugeValue(name, value)`, or `HistogramValue(name, histogram)` to `metrics::write_prometheus(mut writer, samples)` or `write_openmetrics`. Supply the counter family name (for example, `requests` yields `requests_total`). Both exporters write cumulative histogram buckets, count, and sum. OpenMetrics output ends with `# EOF`. Invalid or colliding family names and insufficient writer capacity return an error.

## Local sockets, scatter/gather, and mapped files

`net::unix_listen(mut p, path)` and `net::unix_connect(mut p, path, timeout_ms)` create pool-owned Unix-domain endpoints. A stream supports `send`, `send_all`, `receive`, `shutdown`, and the standard stream specs. A write-side shutdown leaves the read half open. Simulated endpoints communicate through in-memory queues.

`io::WriteVectored` and `io::ReadVectored` apply to files, TCP streams, and Unix streams. `write_vectored2(header, body)` and `write_vectored(buffers)` submit one vector to the host. `read_vectored2(mut first, mut second)` fills the buffers in order. Each result gives the total transferred and may be short. Read destinations must be disjoint. Empty payloads are valid and a vector may contain up to 1024 entries.

`File::lock`, `try_lock`, and `unlock` use `fs::Shared` or `fs::Exclusive` advisory locks. `try_lock` returns `Ok(false)` on contention. Closing a handle releases its lock. A contended synchronous `lock` in a single-threaded simulation reports `WouldBlock`.

`fs::mmap_readonly(mut p, file)` creates a stable, read-only snapshot without changing the file cursor. The sum of live mappings and their one-word handles must fit the pool's remaining budget. Native systems use a file-backed clone on filesystems that support it and otherwise populate a private read-only mapping. The callback borrows the mapped bytes directly, including after the source is closed or truncated.

```trout
use std::fs

fn first_byte(m: fs::Mmap) -> i64 ! Mem {
    fs::with_mapped_bytes(m, |b| core::octet(b, 0))
}
```

For individual offsets, `m.get(i)` returns `Option[u8]`. The reader callback is an immediate, capture-free closure. It can use `b.len`, `core::get(b, i)`, `core::octet(b, i)`, and local scalar computations. `m.close()` releases the mapping immediately. Pool exit releases any remaining mappings. OS mappings, locks, and vectored I/O return typed `Unsupported` on WebAssembly.

`net::interfaces(mut p)` returns each interface's name, numeric index, and typed IP addresses. The index can serve as the scope ID for link-local IPv6. UDP sockets support IPv4 and IPv6 group membership, multicast loopback, outgoing interface selection, IPv4 TTL, and IPv6 hop limit. The virtual network supplies a loopback interface and delivers multicast to matching members.

## URLs and HTTP/1.1

| Module | Operations and conventions |
| --- | --- |
| `std::url` | Pure-Trout RFC 3986 URI parser, resolver, formatter, percent-codec, and `application/x-www-form-urlencoded` query helper using caller-owned pools (`@p ! Alloc(p)`). `parse(mut p, input)` and `parse_reference(mut p, input)` extract `scheme`, `userinfo`, typed `Host` (`Ipv4(net::Ipv4Addr)`, `Ipv6(net::Ipv6Addr)`, `RegName(Str)`), `port`, `path`, `query`, and `fragment`. `remove_dot_segments(mut p, path)`, `join(mut p, base, reference)`, and `format(mut p, u)` implement RFC 3986 §5.2–§5.4 resolution and recomposition. Strict `percent_encode` / `percent_encode_bytes` and `percent_decode` / `percent_decode_bytes` reject malformed `%` escapes (`InvalidPercentEncoding`) and invalid UTF-8 (`InvalidUtf8`). `query_pairs`, `query_get`, and `form_encode` parse and serialize `application/x-www-form-urlencoded` pairs. `Url` also exposes `default_port`, `effective_port`, `username`, `password`, `host_str`, `host_header`, `request_target`, `format`, `join`, `query_pairs`, `query_get`, and `eq`. |
| `std::http` | Pure-Trout HTTP/1.1 client, server, and hardened RFC 9110 / RFC 9112 codec using caller-owned pools (`@p ! Alloc(p)`), explicit effects, and bounded `Limits` (`max_headers`, `max_header_bytes`, `max_line_bytes`, `max_body_bytes`). Provides typed `Method`, `StatusCode`, case-insensitive `Headers`, `Request`, `Response`, `BodyFraming`, reusable `ConnBuf @p`, and incremental `BodyReader`. The wire parser and serializer (`parse_request_head`, `parse_response_head`, `parse_request`, `parse_response`, `decode_chunked_body`, `serialize_chunked_body`, `serialize_request_head`, `serialize_request`, `serialize_response`) reject CRLF/NUL header injection (`HeaderInjection`), ambiguous `Content-Length` + `Transfer-Encoding` combinations and conflicting `Content-Length` values (`ConflictingFraming`), invalid chunked framing, and oversized headers or bodies. `decode_content_encoding` / `encode_content_encoding` and `Request`/`Response` `.decoded_body` / `.encode_body` integrate `std::compress` for `gzip`, `deflate`, `zstd`, and `br` with strict output bounds. |

For HTTP/1.1 and HTTPS clients, `http::request`, `http::get`, `http::post`, and `http::Client` support `http://` over `std::net` and `https://` over `std::tls` (`SystemRoots`, `CustomRoot`, or `Mutual` mTLS), async DNS via `net::resolve`, configurable connect/request timeouts, bounded redirects (`max_redirects`, dropping body/content headers on 303 and POST 301/302, stripping `Authorization`/`Cookie` cross-origin), and optional automatic response decompression (`auto_decompress`). Minimal-effect helpers `request_plain` / `get_plain` / `post_plain` require only `! Async, Net, Clock, Alloc(p)` (ideal for deterministic `@sim_test` loopback with `net::sim_dns_set`), and `request_with_root` omits `! FS, Env` when using explicit DER/PEM trust roots. Persistent keep-alive and streaming request/response bodies use `write_request_head_{tcp,tls}`, `write_body_chunk_{tcp,tls}`, `finish_chunked_{tcp,tls}`, `read_response_head_{tcp,tls}`, `read_body_chunk_{tcp,tls}`, and `send_request_{tcp,tls}`.

For servers, implement `http::Handler` and drive accepted connections with `serve_conn`, `serve_tls_conn`, or `http::Server` (`serve_tcp_once`, `serve_tcp`, `serve_tls_once`, `serve_tls`) over `net::TcpListener` or `tls::TlsListener`. Every connection starts with its own copy of the handler, so a change to a plain field lasts until that connection closes. With `serve_tcp`, a handler that holds a slice shares the slice's elements between connections; the concurrent servers reject a handler with slices or other views. For bounded concurrent serving on a single scheduler thread, use `serve_tcp_concurrent`, `serve_tcp_concurrent_stats`, `serve_tls_concurrent`, or `serve_tls_concurrent_stats` with `ConcurrentServerConfig` (`default_concurrent_config()`: `max_connections = 64`, `per_connection_bytes = 131072`, `overload = Backpressure`, `handshake_timeout_ms = 5000`, `shutdown_grace_ms = 5000`, `max_reject_burst = 16`). Slots are reserved before `accept` (and TLS uses `tls::accept_raw` + per-slot `tls::handshake` so stalled or unauthorized handshakes never stall healthy peers) inside a demand-paged `StackPool::virtual(max_connections * per_connection_bytes)` arena. When at capacity, `OverloadPolicy::Backpressure` pauses admission while continuing to poll completions and shutdown, whereas `OverloadPolicy::Reject503` replies `503 Service Unavailable` (`Connection: close`) on TCP or immediately closes unhandshaked TLS connections for up to `max_reject_burst` arrivals per turn. Shutdown drains in-flight requests up to `shutdown_grace_ms`, cancels remaining slots, and closes all streams and the listener cleanly. The server supports persistent keep-alive connections (`max_requests_per_conn`, `keep_alive_timeout_ms`), per-request read/write deadlines, graceful shutdown via `channel::Channel[bool]`, and structured HTTP error responses (`400`, `408`, `413`, `431`, `501`, `503`). [URL API](../std/url.tr) · [HTTP API](../std/http.tr) · [Concurrent server example](../examples/runnable/concurrent_http_server.tr) · [Integration & simulation tests](../crates/trout-cli/tests/std_url_http.rs) · [Concurrent HTTP/TLS tests](../crates/trout-cli/tests/concurrent_http_tls_232.rs)

## XML, YAML, and Markdown

| Module | Operations and conventions |
| --- | --- |
| `std::xml` | Pure-Trout XML 1.0 (Fifth Edition) and Namespaces in XML 1.0 module using caller-owned pools (`@p ! Alloc(p)`). `reader(input)` / `reader_with(input, XmlOptions)` provide a zero-allocation pull/event `XmlReader` yielding `Decl`, `StartElement`, `EndElement`, `EmptyElement`, `Text`, `CData`, `Comment`, and `ProcessingInstruction`, with zero-allocation `AttrIter` iteration and built-in entity decoding (`unescape`, `unescape_attr` for `&amp;`, `&lt;`, `&gt;`, `&quot;`, `&apos;`, `&#...;`, `&#x...;`). `parse(mut p, input)` / `parse_with(mut p, input, XmlOptions)` build a flat arena `XmlDocument @p` (`NodeId`, `root`, `children`, `attrs`, `attr`, `attr_ns`, `find_child`, `find_child_ns`, `text`, `direct_text`) with full namespace scope resolution. `XmlWriter` (`writer`, `writer_indented`, `writer_with`, `serialize`, `serialize_pretty`) enforces balanced tags and proper text/attribute escaping. Hardened by construction: DTDs, external entities (XXE), and entity expansion ("billion laughs") are unconditionally rejected (`DtdNotAllowed`, `InvalidEntity`), with configurable `max_depth`, `max_attributes`, and `max_nodes` bounds. |
| `std::yaml` | Pure-Trout YAML 1.2 Core Schema parser, serializer, and JSON converter using caller-owned pools (`@p ! Alloc(p)`). Strictly follows YAML 1.2 Core Schema (keeping YAML 1.1 strings like `yes`/`no`/`on`/`off` and sexagesimals like `12:34` as `String`, treating `010` as decimal `10`, `0o10` as octal `8`, `0x...` as hex, and `.inf`/`-.inf`/`.nan` as IEEE-754 floats). Supports single documents (`parse`, `parse_with`) and multi-document streams (`parse_all`, `parse_all_with` with `---` / `...`), block and flow mappings/sequences, plain/single-quoted/double-quoted/literal (`|`) and folded (`>`) block scalars with chomping and indentation indicators, comments, and anchors/aliases (`&` / `*`). Flat arena `Document @p` traversal exposes `root`, `doc_count`, `doc_root`, `kind`, `is_null`, `as_bool`, `as_i64`, `as_f64`, `as_str`, `seq_items`, `seq_get`, `map_entries`, and `map_get` / `field`. Hardened with `max_depth`, `max_nodes`, cycle detection (`AliasCycle`), and an explicit alias-expansion node budget (`max_alias_expansions` / `AliasBudgetExceeded`). `YamlWriter` / `serialize` round-trip documents with Core-Schema-safe quoting, and `to_json` / `to_json_node` emit RFC 8259 JSON. |
| `std::markdown` | Pure-Trout two-phase CommonMark 0.31.2 parser with optional GitHub Flavored Markdown (GFM) extensions (`gfm_options()`), backed by caller-owned flat arena slices (`Document.blocks: Slice[Block]`, `Document.inlines: Slice[Inline]`). Parses ATX and Setext headings, paragraphs, fenced and indented code blocks with info strings, block quotes, tight/loose ordered and unordered lists, thematic breaks, HTML blocks, link reference definitions, backslash escapes, entities, code spans, emphasis/strong (with CommonMark delimiter stack and intraword `_` rules), links, images, autolinks, and hard/soft line breaks. Optional GFM extensions add pipe tables (with column alignment), strikethrough (`~`/`~~`), task lists (`- [x]` / `- [ ]`), and extended autolinks. Built-in safe-by-default HTML renderer (`to_html` / `to_html_with` with `HtmlOptions { safe_html: true }`) HTML-escapes raw HTML blocks/inlines and neutralizes `javascript:`, `vbscript:`, and `data:text/html` URLs (`is_safe_url`); `to_plain_text` extracts plain text. |

[XML API](../std/xml.tr) · [YAML API](../std/yaml.tr) · [Markdown API](../std/markdown.tr) · [Cross-backend tests](../crates/trout-cli/tests/std_xml_yaml_markdown.rs)

## UUIDs, ULIDs, and structured logging

| Module | Operations and conventions |
| --- | --- |
| `std::uuid` | Pure-Trout RFC 9562 `Uuid` and Crockford Base32 `Ulid` value types implementing `slice::Ord`, `collections::Eq`, and `collections::Hash` for direct use as `HashMap` and `BTreeMap` keys. Provides `nil`, `max`, standard namespaces (`namespace_dns`, `namespace_url`, `namespace_oid`, `namespace_x500`), `from_bytes` / `to_bytes` / `write_bytes`, `from_u128` / `to_u128`, `version`, `variant`, `timestamp_ms`, `parse` (case-insensitive canonical hyphenated, 32-char simple hex, and `urn:uuid:...`), and `format` / `format_upper` / `format_simple` / `format_urn`. Generators cover replayable `new_v4() ! Rand` (via `std::rand`), OS CSPRNG `new_v4_secure() ! Rand` (via `std::crypto::secure_fill`, returning `EntropyUnavailable` in `@sim_test` and freestanding Wasm), time-ordered `new_v7() ! Clock, Rand` and deterministic `v7_from_parts`, streaming SHA-1 `new_v5` / `new_v5_bytes`, and SHA-256-based `new_v8_sha256` / `new_v8_sha256_bytes` plus custom `new_v8`. `Ulid` adds `ulid_new() ! Clock, Rand`, `ulid_from_parts`, `ulid_parse` (with Crockford `I`/`L` -> `1` and `O` -> `0` aliases and 128-bit overflow rejection), `ulid_format`, and lossless `Uuid` / `Bytes` / `u128` conversions. |
| `std::log` | Pure-Trout structured leveled logging with zero ambient global mutable state. Defines `Level` (`Trace`, `Debug`, `Info`, `Warn`, `Error`, `Off` implementing `Ord` and `Eq`), `parse_level`, `level_from_env` / `level_from_env_or` (reading `TROUT_LOG` with `! Env`), typed structured `Field` values (`field_str`, `field_i64`, `field_u64`, `field_f64`, `field_bool`, `no_fields`), and bounded caller-pool formatters (`format_logfmt` with proper quoting/escaping and `format_json` emitting RFC 8259 JSON-lines via `std::json`). Explicit `Logger[W: io::Write]` (`logger`, `logger_with_limit`, `stderr_logger`, `log`, `log_at`, `log_plain`, `trace`/`debug`/`info`/`warn`/`error`, and `*_at` variants) short-circuits filtered levels before reading the clock or allocating, enforces `max_record_bytes` (`RecordTooLarge`), and propagates the concrete sink's static effects (`! IO` for `io::Stderr`, `! FS` for `fs::File`, or pure for `io::BytesCursor` with explicit timestamps and deterministic `@sim_test` capture). |

[UUID API](../std/uuid.tr) · [Log API](../std/log.tr) · [Cross-backend tests](../crates/trout-cli/tests/std_uuid_log.rs)

## Verification

Strict verification covers all shipped modules. The regression test in `crates/trout-verify/tests/stdlib.rs` links the same source tree and enforces minimum counts.

| Measurement | Before the contract sweep | Current |
| --- | ---: | ---: |
| Symbols with proven obligations | 34 | 98 |
| Symbols with zero obligations | 461 | 2389 |
| Proven obligations | 71 | 258 |
| Unknown / refuted obligations | 0 / 0 | 0 / 0 |

For example, `slice::find` proves that a successful index is in bounds and contains the key. `bytes::compare` proves its result is in `[-1, 1]` and a zero result implies equal lengths. `clock::difference` proves the nonnegative millisecond count stored by `saturating_sub`. The JSON container length accessors similarly wrap the proven scalar from `count_entries` in `Some`.

The generated API labels a symbol with proved obligations `✓ proven (N)`. A `○ 0 obligations` label means verification generated no proof obligations for that symbol. A count such as `✓ proven (3, 1 runtime-checked)` means one index bound in a contract-free function is checked at run time (trap 105) rather than proved. All symbols in `std::cli`, `std::fs`, `std::io`, and `std::path` currently have zero obligations. Native tests exercise text search offsets, binary search on duplicate keys, collection sizes at capacity, and system behavior.

Run these commands from a checkout to reproduce the counts, run both native backends, and inspect public signatures, contracts, and proof badges.

```sh
trout fmt --check std/*.tr
trout verify --strict --json std/*.tr
trout test --backend cranelift std/*.tr
trout test --release std/*.tr
trout doc --format markdown -o /tmp/trout-std-doc std/*.tr
```
