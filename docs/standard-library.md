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

## Text and numbers

| Module | Operations and conventions |
| --- | --- |
| `std::str` | `slice(s, lo, hi)` uses half-open byte offsets and checks both UTF-8 boundaries. `find` returns a byte offset or `-1`. `split` splits at the first match. `starts_with`, `ends_with`, and Unicode whitespace `trim` also return or inspect views of the input. |
| `std::bytes` | The same operations work on arbitrary bytes. `trim` recognizes ASCII whitespace. `is_utf8` validates a whole buffer. Both text modules expose `next_codepoint(s, at)`, returning `Some((scalar, next_offset))` for a valid next scalar. |
| `std::fmt` | `writer(mut p, capacity)`, `write_str`, `write_byte`, `remaining`, and `finish` implement bounded formatting. Formatters cover signed and unsigned decimal, lowercase hexadecimal, floats, and booleans. `join(mut p, parts, separator)` joins a slice of strings. Checked parse functions return `Option`, including for integer overflow. The existing `i64::parse`, `u64::parse`, `f64::parse`, and `fmt::concat*` spellings resolve into this module. |
| `std::math` | `abs`, `min`, `max`, `sqrt`, `mul_add`, `is_finite`, `is_nan`, and `canonical` operate on binary64 values. `min` and `max` select the numeric operand when one operand is NaN and order signed zero. NaN results have bits `0x7ff8000000000000`. `mul_add` uses one rounding. |

## Slices and collections

`std::slice::split_mut(mut xs, mid)` returns disjoint half-open views, including empty ends, or `None` for an invalid split. `swap` returns `false` if either index is out of bounds. `sort` uses stable in-place insertion sort. On a sorted slice, `binary_search` returns the first matching index or `-1`. `map_slice(xs, mut p, f)` and `filter_slice(xs, mut p, f)` run a synchronous callback in source order and return a pool-backed slice.

The constructors in `std::collections` take a pool and a fixed capacity. Allocation failure returns `Err(PoolFull)`. A full collection reports failure when inserting a new element.

| Constructor | Operations |
| --- | --- |
| `vector[T]` | `push`, `pop` |
| `ring_buf[T]` | FIFO `enqueue` and `dequeue` |
| `hash_map[K, V]` | `insert`, `lookup`, `remove`, and `entry(map, slot)` |
| `hash_set[T]` | `add`, `contains`, and `discard` |

Map and set keys can be integers, booleans, or immutable strings. Hashing uses a fixed seed, little-endian integer bytes, and UTF-8 string bytes. The table probes consecutive slots and repairs the probe sequence after removal. To iterate, visit slots from zero up to capacity. Equal capacities and equal operation sequences produce equal iteration order on both architectures. Inserting an existing key updates it even in a full table.

## JSON

`std::json::parse(mut p, text)` validates one JSON value and copies its source into the pool. It accepts up to 128 nested arrays and objects, validates number syntax and Unicode escape pairs, and distinguishes `InvalidJson` from `JsonPoolFull`. `child(value, index)` and `field(value, key)` return views of that storage. Field lookup compares decoded names and returns the first matching member. `serialize(mut p, value)` produces compact JSON, preserving member order, number spellings, and string escapes. Reserve space for a working buffer and the finished string. The grammar follows [RFC 8259](https://www.rfc-editor.org/rfc/rfc8259).

## System interfaces

| Module | Operations and ownership |
| --- | --- |
| `std::io` | `stdin(mut p, limit)` reads up to the limit. `stdout` and `stderr` write binary data. Use `stdout_text` and `stderr_text` for strings. `reader` with `next_byte` distinguishes EOF from a read error. A `buffered_writer` accepts `put` and requires `flush` for its final bytes. Stream operations require `! IO`. |
| `std::env` | `args(mut p, max_bytes_per_arg)`, `var(mut p, key, limit)`, and `current_dir(mut p, limit)` return bounded UTF-8 data and require `! Env`. The pure `exit_code` maps out-of-range statuses to 1. |
| `std::fs` | `open`, `create`, `read`, `write`, `read_file`, and `write_file` require `! FS`. A pool owns each linear `File`. Close it explicitly with `close(move file)` or let the owner close outstanding handles in reverse opening order at scope exit. `basename` and `parent` operate on path text. |

A native `@sim_test` uses an isolated in-memory filesystem. The test runner repeats the body with a fresh simulator at the same seed and checks file contents, open/close order, and outstanding handles. Ordinary binaries use host files. Direct process-environment or stream access in a simulation requires a mock.

## Verification

From a repository checkout, the following commands exercise the shipped sources.

```sh
trout fmt --check std/*.tr
trout verify --strict std/*.tr
trout test --backend cranelift std/*.tr
trout test --release std/*.tr
```

Add `--json` to verification to inspect obligations per function. They include the split-point contract, all four indexed accesses in `swap`, decimal and hex digit ranges, UTF-8 lead widths, the hash probe bound, and exit-code bounds. Differential tests exercise the algorithms through the interpreter, Cranelift, and LLVM, including malformed inputs, capacity limits, and virtual and host file operations.
