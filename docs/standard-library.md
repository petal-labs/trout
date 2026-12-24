# Trout standard library

Import a module with `use std::name`. An optional `as` alias applies only to the importing file. This example trims a UTF-8 string, builds a greeting in a caller-owned pool, and writes it to stdout.

```trout
use std::str as text
use std::fmt
use std::io

fn main() -> i64 ! IO {
    pool p = StackPool::fixed(128)
    let greeting = match fmt::concat(mut p, "Hello, ", text::trim("  Trout  ")) {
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
| `std::str` | `slice(s, lo, hi)` checks both UTF-8 boundaries of a half-open byte range. `find` and `rfind` return byte offsets or `-1`. `char_count` counts Unicode scalars. Use `contains`, `starts_with`, `ends_with`, `strip_prefix`, `strip_suffix`, `is_empty`, and Unicode whitespace `trim`, `trim_start`, or `trim_end` on existing text. |
| `std::bytes` | `slice`, `find`, `split`, `contains`, prefix/suffix checks, and ASCII `trim` work on arbitrary bytes. `is_utf8` validates a buffer. `index_of_byte`, `equal`, and unsigned lexicographic `compare` inspect bytes. `fill` and `copy_into` write into an existing buffer. The `read_u16_le` / `write_u16_le` family covers 16-, 32-, and 64-bit words in both byte orders. Reads return `None` and writes return `false` when the word does not fit. |
| `std::text` | Generic `matches_at[T]`, `find[T]`, and UTF-8 `decode[T]` supply the shared string and byte operations. `lead_width` returns 1–4 for a valid leading byte and 0 for a continuation or invalid lead. Both `str` and `bytes` expose `next_codepoint(s, at)`, returning `Some((scalar, next_offset))` for a valid next scalar. |
| `std::fmt` | `writer(mut p, capacity)` creates a bounded `Writer`. Its methods write text, bytes, lines, signed and unsigned decimal, hex, floats, or booleans. Check the returned boolean and inspect `written()` and `remaining()`. `finish_view()` shares the writable storage, `finish(mut p)` copies an immutable UTF-8 snapshot, and `clear()` resets the cursor. `join`, `format_*`, and checked `parse_*` are also available. The `i64::parse`, `u64::parse`, `f64::parse`, and `fmt::concat*` spellings resolve into this module. |
| `std::math` | Binary64 operations include `abs`, `min`, `max`, `sqrt`, single-rounding `mul_add`, `is_finite`, `is_nan`, `canonical`, `trunc`, `floor`, `ceil`, `round` (ties away from zero), `clamp`, and `signum`. `min` and `max` select the numeric operand when one is NaN and order signed zero. Canonical NaN has bits `0x7ff8000000000000`. Integer helpers include `min_i64`, `max_i64`, `clamp_i64` (requires ordered bounds), `abs_i64` (excludes `i64::MIN`), and `gcd`. |

For strings, `split` separates the first match. Start `next_split` or `next_line` at byte zero and pass the returned cursor back until `None`. A nonempty split delimiter preserves empty fields. An empty delimiter yields individual scalars. `split_all` and `lines` collect views into a pool-backed slice. Case folding in `eq_ignore_ascii_case`, `to_ascii_lower`, and `to_ascii_upper` affects ASCII only. The case conversions, `repeat`, and `replace` take an output pool.

## Slices and collections

`std::slice::split_mut(mut xs, mid)` returns disjoint half-open views, including empty ends, or `None` for an invalid split. `swap` returns `false` for an invalid index. `sort` uses in-place, unstable heapsort with a small-slice insertion sort and O(n log n) worst-case time. Call `insertion_sort` for a stable ordering. `reverse` mutates the slice and `is_sorted` checks its order.

`find` and `binary_search` return the first matching index or `-1`. Only `binary_search` needs sorted input. Use `contains` for a membership test. `map_slice` and `filter_slice` allocate their results in the supplied pool. `fold`, `any`, and `all` consume callbacks in source order, with `any` and `all` stopping when their result is decided.

The constructors in `std::collections` take a pool and fixed capacity. Allocation failure returns `Err(PoolFull)`. All four collections expose `len()`, `capacity()`, `is_empty()`, and `clear()`. Type arguments on the constructor carry through to the receiver's methods. For example, a `hash_map[Str, i64]` accepts `map.get("count")` and returns an `Option[i64]`.

| Constructor | Methods |
| --- | --- |
| `vector[T]` | `push`, `pop`, `get`, `set`, `last`, `truncate`, `swap_remove`, `is_full`, and `extend_slice`. `as_slice(mut p)` copies active elements into contiguous storage. |
| `ring_buf[T]` | FIFO `enqueue`, `dequeue`, `peek`, and `is_full`. |
| `hash_map[K, V]` | `insert`, `get` / `lookup`, `contains_key`, `remove`, and `entry(slot)`. |
| `hash_set[T]` | `add`, `contains`, and `discard`. |

Map and set keys can be integers, booleans, or immutable strings. Hashing uses a fixed seed, little-endian integer bytes, and UTF-8 string bytes. The table probes consecutive slots and repairs the probe sequence after removal. To iterate over a map, call `entry(slot)` for slots from zero up to capacity. Equal capacities and equal operation sequences produce equal iteration order on both architectures. A full map accepts an update to an existing key and rejects insertion of a new one.

## JSON, encodings, and hashes

`std::json::parse(mut p, text)` validates one value and copies its source into the pool. It accepts up to 128 nested arrays and objects, validates number syntax and Unicode escape pairs, and distinguishes `InvalidJson` from `JsonPoolFull`. A `Value` exposes `kind()`, `is_null()`, `raw()`, `as_bool()`, `as_i64()`, and `as_f64()`. `as_str(mut p)` decodes escapes into caller-owned storage. `child(index)` and `field(key)` return views. Field lookup compares decoded names and returns the first matching member. Use `array_len()`, `object_len()`, `has_field(key)`, or `field_at(mut p, index)` to inspect a container.

`value.serialize(mut p)` produces compact JSON and preserves member order, number spellings, and string escapes. For new output, `json::writer(mut p, capacity)` creates a `JsonWriter`. Open and close arrays or objects, call `key` before an object member, and use `write_str`, numeric writers, `write_bool`, `write_null`, or `write_raw` with a parsed value. Each write returns a boolean. `finish(mut p)` requires one complete root and allocates the immutable result. Budget for both the working buffer and the finished text. The grammar follows [RFC 8259](https://www.rfc-editor.org/rfc/rfc8259).

| Module | Operations and conventions |
| --- | --- |
| `std::encoding` | `hex_encode` produces lowercase hex and `hex_decode` accepts either case. Standard Base64 uses padding and Base64url is unpadded. Use the matching `base64_encode` / `base64_decode` or `base64url_encode` / `base64url_decode` pair. `hex_encoded_len` and `base64_encoded_len` give output sizes for their documented input domains. `csv_parse_row` accepts one record with optional final CRLF. `csv_format_row` quotes fields as needed and omits the trailing CRLF. |
| `std::hash` | `fnv1a64` hashes bytes, `fnv1a64_str` hashes UTF-8 text, and `crc32` returns a 32-bit checksum. `sha256(mut p, bytes)` returns 32 digest bytes and `sha256_hex(mut p, bytes)` returns 64 lowercase hex characters. |

## Paths, programs, and system interfaces

| Module | Operations and ownership |
| --- | --- |
| `std::path` | Lexical slash-separated paths. `basename`, `parent`, `stem`, `ext`, and `is_abs` inspect existing text. `join(mut p, a, b)` uses an absolute `b` as the whole result. `normalize(mut p, path)` handles repeated separators, `.`, and `..`. Leading relative `..` survives and an absolute path stops at its root. |
| `std::cli` | `parse(mut p, argv)` expects the program name at index zero. `parse_known` takes separate lists of switch and valued-option spellings and accepts negative integer values. `--` ends option parsing. Inspect `program_name`, `positionals`, `has_flag`, `option_str`, and `option_i64`. Repeated options resolve to their last occurrence. `parse_env` reads the process arguments with `! Env`. |
| `std::io` | `stdin` and `stdin_text` take a pool and byte limit. A `Reader` exposes `next_byte()` and `read_line(mut p, max_len)`. It returns `Ok(None)` at EOF and `Err(IoFailed)` for invalid UTF-8 or an overlong line. An overlong line is consumed through its terminator. Use `stdout` / `stderr` for bytes or their `_text` variants for strings. `print` writes text and `eprintln` appends LF on stderr. A `BufferedWriter` supports `put`, `write_str`, `write_line`, and `write_bytes`. Call `flush()` for the final bytes. Stream operations require `! IO`. |
| `std::env` | `arg_count`, `args(mut p, max_bytes_per_arg)`, `var(mut p, key, limit)`, and `current_dir(mut p, limit)` read the process environment with `! Env`. The pure `exit_code` preserves statuses from 0 to 255 and maps other values to 1. |
| `std::fs` | `path_exists`, `is_file`, `is_dir`, `create_dir`, `create_dir_all`, `remove_file`, `remove_dir`, and `rename` require `! FS`. `open`, `create`, and `open_append` attach a linear `File` to a pool. Close it with `close(move file)` or let the pool close outstanding handles in reverse opening order. Use `read_file`, `write_file`, or `append_file` for bytes and `read_to_str` or `write_str_file` for UTF-8. `read_dir` needs room for every name plus a NUL byte per entry. The `basename` and `parent` wrappers forward to `std::path`. |
| `std::net` | TCP `listen`, `connect`, and `accept` produce pool-owned handles. Stream methods include `send_all`, `send_text`, `receive_exact`, and `read_until`. The latter consumes through the delimiter and leaves subsequent bytes on the stream. Timeouts apply per underlying transfer. `udp_bind`, `send_to`, and `recv_from` support datagrams. Await asynchronous operations with `! Async, Net` and close handles when finished. |
| `std::clock` | `now()` reads an `Instant` with `! Clock`. Construct durations with `from_millis` or `from_secs`, inspect them with `as_millis` and `is_zero`, and use `elapsed`, `checked_add`, or `saturating_sub` for arithmetic. Checked constructors and addition return `None` for unrepresentable results. `sleep` and `sleep_ms` require `! Async, Clock`. |
| `std::rand` | `fill`, `next_u64`, `next_bool`, `below`, `range_i64`, and in-place `shuffle` use `! Rand`. The upper bound in `below` and `range_i64` is exclusive. |
| `std::testing` | In an `@sim_test` with `! Rand`, `check_i64` and `check_pair_i64` run predicates over inclusive ranges. Results report cases run, original failing inputs, and shrunk counterexamples. `check_bytes` reuses a pool-backed buffer across cases and returns whether all cases passed. |

Native and WASI `@sim_test` cases use an isolated in-memory filesystem. The runner repeats the body with a fresh simulator at the same seed and checks file contents, open/close order, and outstanding handles. Direct process-environment or stream access in a simulation requires a mock.

Outside simulation, native binaries use host files and sockets. WASI Preview 1 commands can use standard streams and files under directories the runner preopens. A freestanding module sends `println` output to host callbacks and has no ambient filesystem. Live TCP and UDP require a native target. The target capability table covers clocks, entropy and pool helpers as well. [Runtime capabilities](spec-v0.3.md#runtime-capabilities) · [WASI starter apps](../examples/wasm/#run-trout-as-a-wasi-command)

## Verification

Strict verification of all 19 shipped modules produces the following counts. The regression test in `crates/trout-verify/tests/stdlib.rs` links the same source tree and enforces the current floors.

| Measurement | Before the contract sweep | After |
| --- | ---: | ---: |
| Symbols with proven obligations | 34 | 50 |
| Symbols with zero obligations | 461 | 445 |
| Proven obligations | 71 | 111 |
| Tier 0 / Tier 1 obligations | 71 / 0 | 111 / 0 |
| Unknown / refuted obligations | 0 / 0 | 0 / 0 |

For example, `slice::find` proves that a successful index is in bounds and contains the key. `bytes::compare` proves its result is in `[-1, 1]` and a zero result implies equal lengths. `clock::difference` proves the nonnegative millisecond count stored by `saturating_sub`. The JSON container length accessors similarly wrap the proven scalar from `count_entries` in `Some`.

The generated API labels a symbol with proved obligations `✓ proven (N)`. A `○ 0 obligations` label means verification generated no proof obligations for that symbol. All symbols in `std::cli`, `std::fs`, `std::io`, and `std::path` currently have zero obligations. Native tests exercise text search offsets, binary search on duplicate keys, collection sizes at capacity, and system behavior.

Run these commands from a checkout to reproduce the counts, run both native backends, and inspect public signatures, contracts, and proof badges.

```sh
trout fmt --check std/*.tr
trout verify --strict --json std/*.tr
trout test --backend cranelift std/*.tr
trout test --release std/*.tr
trout doc --format markdown -o /tmp/trout-std-doc std/*.tr
```
