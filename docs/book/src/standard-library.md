# Standard Library by Example

Import a standard module with `use std::name`. A grouped import brings selected names into the file. Here `clean_text` names `std::str::trim`, while `coll` names the collections module. The examples below are standalone Trout tests.

## Count entries with a vector and a map

Give the collection its type arguments at construction. Method calls then use the receiver's element and key types.

```trout
use std::str::{trim as clean_text, starts_with}

use std::collections as coll

@test
fn count_entries() {
    let clean = clean_text("  hello-trout  ")
    assert_eq(clean, "hello-trout")
    assert(starts_with(clean, "hello"))
    pool p = StackPool::fixed(8192)
    let mut vec = match coll::vector[i64](mut p, 4) {
        Ok(v) => v,
        Err(_) => {
            assert(false)
            return
        },
    }
    assert(vec.push(10))
    assert(vec.push(20))
    assert_eq(vec.len(), 2)
    let mut map = match coll::hash_map[Str, i64](mut p, 8) {
        Ok(m) => m,
        Err(_) => {
            assert(false)
            return
        },
    }
    assert(map.insert(clean, vec.len()))
    let got = match map.get("hello-trout") {
        Some(v) => v,
        None => -1,
    }
    assert_eq(got, 2)
}
```

## Write a JSON object

A `json::JsonWriter` tracks the current array or object. Its methods report whether each key or value fits and is valid at that position. Finishing a complete value copies its UTF-8 text into the supplied pool.

```trout
use std::json

fn encode_count(mut p: @stack, n: i64) -> Result[Str, json::JsonError] @p ! Alloc(p) {
    let mut w: json::JsonWriter = json::writer(mut p, 32)?
    if !w.begin_object() || !w.key("count") || !w.write_i64(n) || !w.end_object() {
        return Err(json::JsonPoolFull)
    }
    w.finish(mut p)
}

@test
fn write_count() {
    pool p = StackPool::fixed(256)
    assert_eq(match encode_count(mut p, 2) {
        Ok(text) => text,
        Err(_) => "",
    }, "{\"count\":2}")
}
```

## Decode the stem of a path

`path::stem` returns a view of the file name. Both codecs allocate their output in the caller's pool.

```trout
use std::path

use std::encoding

fn blob_id(mut p: @stack, name: Str) -> Result[Str, encoding::EncodingError] @p ! Alloc(p) {
    let bytes = encoding::hex_decode(mut p, path::stem(name))?
    encoding::base64url_encode(mut p, bytes)
}

@test
fn identify_blob() {
    pool p = StackPool::fixed(256)
    assert_eq(match blob_id(mut p, "/blobs/636174.hex") {
        Ok(id) => id,
        Err(_) => "",
    }, "Y2F0")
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

## Check a property over a range

`check_i64` draws from an inclusive interval. The simulator replays the same random inputs for a given seed. A failing result includes the original input and the failing input left after shrinking.

```trout
use std::testing

use std::math

@sim_test
fn clamp_stays_in_range() ! Rand {
    let result = match testing::check_i64(32, -100, 100, |x| {
        let y = math::clamp_i64(x, -4, 4)
        y >= -4 && y <= 4
    }) {
        Ok(r) => r,
        Err(_) => {
            assert(false)
            return
        },
    }
    assert(result.passed)
    assert_eq(result.cases_run, 32)
}
```
