# Stack Pools, Regions & Typed Pools

Dynamic allocation in Trout is always explicit, bounded, and region-scoped. Functions never allocate on a hidden global heap.

## Caller-Supplied `@stack` Pools & `@p` Regions

To allocate dynamically, take `mut p: @stack`, declare `! Alloc(p)`, and annotate returned pool-backed values with `@p`. At scope exit, a local `pool p = StackPool::fixed(N)` rolls back in `O(1)` time after running LIFO linear cleanup:

```trout
use std::fmt

pub fn format_pair(mut p: @stack, key: Str, val: i64) -> Result[Str @p, PoolFull] ! Alloc(p) {
    let head = fmt::concat(mut p, key, "=")?
    let full = fmt::concat_u64(mut p, head, val)?
    Ok(full)
}

pub fn scale_slice(xs: Slice[i64], factor: i64, mut p: @stack) -> Result[Slice[i64] @p, PoolFull] ! Alloc(p) {
    let mut out = p.try_alloc_slice[i64](xs.len, 0)?
    for i in 0..xs.len {
        out[i] = xs[i] *% factor
    }
    Ok(out.freeze())
}

@test
fn test_stack_pool_formatting_and_slices() {
    pool p = StackPool::fixed(4096)
    let text = match format_pair(mut p, "items", 3) {
        Ok(s) => s,
        Err(_) => "err",
    }
    assert_eq(text, "items=3")
    let input: Slice[i64] = [2, 4, 6]
    let scaled = match scale_slice(input, 10, mut p) {
        Ok(s) => s,
        Err(_) => input,
    }
    assert_eq(scaled.len, 3)
    assert_eq(scaled[0], 20)
    assert_eq(scaled[2], 60)
}
```

### What a call may keep

A pool-backed value can't outlive its pool, including when another function stores it. Trout works out from each function's body which arguments it keeps, in its result or in another argument. An argument that the function only reads or copies can come from a shorter-lived pool:

```trout
use std::fmt

fn write_numbers(mut w: fmt::Writer, count: i64) -> bool {
    for i in 0..count {
        // `line` is gone after each iteration. `write_line` copies the text.
        pool line = StackPool::fixed(64)
        let text = match fmt::format_i64(mut line, i) {
            Ok(s) => s,
            Err(_) => return false,
        }
        if !w.write_line(text) {
            return false
        }
    }
    true
}

@test
fn test_short_lived_lines() {
    pool p = StackPool::fixed(1024)
    match fmt::writer(mut p, 400) {
        Ok(w) => {
            let mut out = w
            assert(write_numbers(mut out, 3))
            assert_eq(out.written(), 6)
        },
        Err(_) => assert(false),
    }
}
```

If a function does keep the value, the error names the value, its pool, the function and the place it would end up:

```text
main.tr:14:22: main: pool-backed value `s` escapes its owner's lexical scope: it belongs to pool `inner`, and `put` keeps it in `k`, which lives longer
```

To fix it, copy the value into the longer-lived pool first, for example with `Str::from_lit(mut p, s)`. `HashMap::insert` keeps the key you pass, also when it replaces a value.

`trout build`, `run` and `test` report these errors. `trout check` doesn't yet ([#368](https://github.com/petal-labs/trout/issues/368)).

## Typed Pools (`ArenaPool`, `SlicePool`, `SlotPool`) & Scoped `dyn Spec`

Beyond bump-allocated `@stack` scratch pools, Trout provides fixed-capacity typed pools and zero-GC dynamic dispatch via 2-word static vtables (`dyn Spec` and `Box[dyn Spec] @p`):

```trout
pub spec Metric {
    pub fn compute(self, x: i64) -> i64
}

pub struct DoubleMetric {
    pub offset: i64,
}

impl Metric for DoubleMetric {
    pub fn compute(self, x: i64) -> i64 {
        x * 2 + self.offset
    }
}

pub fn run_metric(m: dyn Metric, x: i64) -> i64 {
    m.compute(x)
}

@test
fn test_typed_pools_and_dyn_spec() {
    // Monotonic ArenaPool
    let mut arena = ArenaPool::fixed(4)
    let idx = match arena.try_push(99) {
        Ok(i) => i,
        Err(_) => -1,
    }
    assert_eq(idx, 0)
    assert_eq(arena.len(), 1)
    // Transactional SlicePool rollback
    let mut sp = SlicePool::fixed(4)
    let _ = sp.try_push(10)
    let mark = sp.mark()
    let _ = sp.try_push(20)
    sp.rollback_to(mark)
    assert_eq(sp.len(), 1)
    // Generational SlotPool prevents stale-handle ABA reuse
    let mut slots = SlotPool::fixed(2)
    let h1 = match slots.try_insert(777) {
        Ok(h) => h,
        Err(_) => 0,
    }
    let _ = slots.remove(h1)
    let h2 = match slots.try_insert(888) {
        Ok(h) => h,
        Err(_) => 0,
    }
    let stale = match slots.get(h1) {
        Some(v) => v,
        None => -1,
    }
    let fresh = match slots.get(h2) {
        Some(v) => v,
        None => -1,
    }
    assert_eq(stale, -1)
    assert_eq(fresh, 888)
    // Scoped dyn Spec and pool-boxed Box[dyn Spec] @p
    let m = DoubleMetric { offset: 5 }
    assert_eq(run_metric(m, 10), 25)
    pool p = StackPool::fixed(1024)
    let boxed = p.alloc_box[dyn Metric](DoubleMetric { offset: 1 })
    assert_eq(boxed.compute(7), 15)
}
```
