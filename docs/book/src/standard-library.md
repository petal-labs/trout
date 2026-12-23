# Standard Library by Example

Trout ships a self-hosted, formally verified standard library under `std/` (`std::str`, `std::bytes`, `std::fmt`, `std::slice`, `std::collections`, `std::math`, `std::json`, `std::io`, `std::env`, `std::fs`, `std::clock`, `std::rand`, `std::net`, `std::text`).

Import modules with `use std::<name>` (with optional file-local `as <alias>`):

## Text, Collections & JSON

```trout
use std::str as text

use std::collections as coll

use std::json

@test
fn test_stdlib_text_collections_json() {
    // UTF-8 trimming and prefix checks
    let clean = text::trim("  hello-trout  ")
    assert_eq(clean, "hello-trout")
    assert(text::starts_with(clean, "hello"))
    // Pool-backed deterministic Vec and HashMap
    pool p = StackPool::fixed(8192)
    let mut vec = match coll::vector[i64](mut p, 4) {
        Ok(v) => v,
        Err(_) => {
            assert(false)
            return
        },
    }
    assert(coll::push[i64](mut vec, 10))
    assert(coll::push[i64](mut vec, 20))
    assert_eq(vec.len, 2)
    let mut map = match coll::hash_map[Str, i64](mut p, 8) {
        Ok(m) => m,
        Err(_) => {
            assert(false)
            return
        },
    }
    assert(coll::insert[Str, i64](mut map, "alpha", 7))
    let got = match coll::lookup[Str, i64](map, "alpha") {
        Some(v) => v,
        None => -1,
    }
    assert_eq(got, 7)
    // RFC 8259 JSON parse and field lookup
    let doc = match json::parse(mut p, "{\"lang\":\"trout\",\"v\":2}") {
        Ok(v) => v,
        Err(_) => {
            assert(false)
            return
        },
    }
    let has_lang = match json::field(doc, "lang") {
        Some(_) => true,
        None => false,
    }
    assert(has_lang)
}
```

## Slice Sorting, Binary Search & Deterministic Math

```trout
use std::slice

use std::math

@test
fn test_slice_and_math() {
    pool p = StackPool::fixed(1024)
    let mut nums = match p.try_alloc_slice[i64](4, 0) {
        Ok(s) => s,
        Err(_) => {
            assert(false)
            return
        },
    }
    nums[0] = 30
    nums[1] = 10
    nums[2] = 40
    nums[3] = 20
    slice::sort[i64](mut nums)
    let frozen = nums.freeze()
    assert_eq(frozen[0], 10)
    assert_eq(frozen[3], 40)
    assert_eq(slice::binary_search[i64](frozen, 30), 2)
    assert_eq(math::abs(-3.5), 3.5)
    assert(math::is_finite(math::sqrt(9.0)))
}
```
