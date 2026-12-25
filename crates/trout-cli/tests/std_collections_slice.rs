//! Three-way parity (MIR interp == Cranelift == LLVM -O3) and Tier 0/1 verification tests
//! for `std::collections`, `std::slice`, and `std::math`.
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

struct Project(PathBuf);

impl Project {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "trout_std_coll_slice_math_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("trout.toml"),
            "[package]\nname = \"client\"\nentry = \"src/main.tr\"\n",
        )
        .unwrap();
        Self(dir)
    }

    fn write(&self, path: &str, src: &str) {
        let p = self.0.join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, src).unwrap();
    }

    fn cmd(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_trout"))
            .current_dir(&self.0)
            .args(args)
            .env_remove("TROUT_STD_PATH")
            .output()
            .unwrap()
    }

    fn cmd_tier0(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_trout"))
            .current_dir(&self.0)
            .args(args)
            .env_remove("TROUT_STD_PATH")
            .env("TROUT_CVC5", "/nonexistent")
            .env("HOME", "/nonexistent")
            .output()
            .unwrap()
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn success(out: Output) -> String {
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn parity(source: &str, expected: &str, step_limit: usize) {
    let p = Project::new();
    p.write("src/main.tr", source);
    for backend in ["cranelift", "llvm"] {
        let out = success(p.cmd(&[
            "build",
            "--bin",
            "--backend",
            backend,
            "-o",
            "app",
            "src/main.tr",
        ]));
        let run = Command::new(p.0.join("app"))
            .current_dir(&p.0)
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "{backend}: {out}\n{}",
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&run.stdout),
            expected,
            "mismatch on backend={backend}"
        );
    }
    let project = trout_check::resolve_project(&p.0).unwrap();
    let files: Vec<_> = project.files.into_iter().map(|(_, _, ast)| ast).collect();
    let mir = trout_mir::lower_to_mir("std_test", &files, &Default::default()).unwrap();
    let mut runtime = trout_runtime::SimRuntime::seeded(91);
    let output = trout_mir::interp::run_mir_fn_with_files(
        &mir,
        "trout_main",
        &[],
        step_limit,
        runtime.files_mut(),
    )
    .unwrap();
    assert_eq!(output.ret_i64, 0);
    assert_eq!(runtime.files_mut().active(), 0);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout_bytes),
        expected,
        "mismatch on MIR interpreter"
    );
}

#[test]
fn byte_cursor_and_endian_codecs_agree_across_backends() {
    parity(
        include_str!("fixtures/byte_cursor.tr"),
        "byte cursor\n",
        2_000_000,
    );
}

#[test]
fn ordered_collections_agree_across_backends() {
    parity(
        include_str!("fixtures/ordered_collections.tr"),
        "ordered collections\n",
        20_000_000,
    );
}

#[test]
fn collections_generic_impl_methods_and_interop_three_way_parity() {
    parity(
        r#"use std::collections as c
use std::slice

fn unwrap_i64(opt: Option[i64]) -> i64 {
    match opt {
        Some(v) => v,
        None => -999,
    }
}

fn main() -> i64 ! IO {
    pool p = StackPool::fixed(16384)

    // Vec[T] methods + as_slice interop with std::slice
    let mut v = match c::vector[i64](mut p, 6) { Ok(x) => x, Err(_) => return 1 }
    println(v.is_empty())
    println(v.capacity())
    println(v.push(40))
    println(v.push(10))
    println(v.push(30))
    println(v.len())
    println(unwrap_i64(v.last()))
    println(v.set(1, 15))
    println(unwrap_i64(v.get(1)))
    println(unwrap_i64(v.swap_remove(0)))
    println(unwrap_i64(v.get(0)))
    let batch: Slice[i64] = [5, 25, 20, 1]
    println(v.extend_slice(batch))
    println(v.is_full())
    let extra: Slice[i64] = [99]
    println(v.extend_slice(extra))
    let mut view = match v.as_slice(mut p) { Ok(s) => s, Err(_) => return 2 }
    slice::sort[i64](mut view)
    println(slice::is_sorted[i64](view))
    println(slice::binary_search[i64](view, 20))
    println(slice::fold[i64, i64](view, 0, |acc, x| acc + x))
    v.truncate(3)
    println(v.len())
    println(unwrap_i64(v.pop()))
    v.clear()
    println(v.is_empty())

    // Vec[Str] methods + as_slice interop with slice::reverse and slice::contains
    let mut words = match c::vector[Str](mut p, 3) { Ok(x) => x, Err(_) => return 3 }
    let _ = words.push("cherry")
    let _ = words.push("apple")
    let _ = words.push("banana")
    let mut wslice = match words.as_slice(mut p) { Ok(s) => s, Err(_) => return 4 }
    slice::reverse[Str](mut wslice)
    println(match core::get(wslice, 0) { Some(s) => s, None => "?" })
    println(match core::get(wslice, 2) { Some(s) => s, None => "?" })
    println(slice::contains[Str](wslice, "apple"))
    println(slice::contains[Str](wslice, "pear"))

    // RingBuf[T] wrap-around cycles
    let mut r = match c::ring_buf[i64](mut p, 3) { Ok(x) => x, Err(_) => return 5 }
    println(r.is_empty())
    let _ = r.enqueue(1)
    let _ = r.enqueue(2)
    let _ = r.enqueue(3)
    println(r.is_full())
    println(r.enqueue(4))
    println(unwrap_i64(r.peek()))
    println(unwrap_i64(r.dequeue()))
    let _ = r.enqueue(4)
    println(unwrap_i64(r.dequeue()))
    let _ = r.enqueue(5)
    println(unwrap_i64(r.peek()))
    println(r.len())
    r.clear()
    println(r.is_empty())

    // HashMap[K, V] and HashSet[T] methods + free-function backwards compatibility
    let mut m = match c::hash_map[Str, i64](mut p, 4) { Ok(x) => x, Err(_) => return 6 }
    println(m.is_empty())
    let _ = m.insert("k1", 11)
    let _ = c::insert[Str, i64](mut m, "k2", 22)
    println(m.contains_key("k1"))
    println(m.contains_key("k9"))
    println(unwrap_i64(m.get("k1")))
    println(unwrap_i64(m.lookup("k2")))
    println(m.len())
    println(unwrap_i64(m.remove("k1")))
    m.clear()
    println(m.is_empty())

    let mut hs = match c::hash_set[i64](mut p, 4) { Ok(x) => x, Err(_) => return 7 }
    let _ = hs.add(7)
    let _ = c::add[i64](mut hs, 9)
    println(hs.len())
    println(hs.contains(7))
    println(hs.discard(7))
    println(hs.contains(7))
    hs.clear()
    println(hs.is_empty())
    0
}"#,
        concat!(
            "1\n6\n1\n1\n1\n3\n30\n1\n15\n40\n30\n1\n1\n0\n1\n3\n96\n3\n5\n1\n",
            "banana\ncherry\n1\n0\n",
            "1\n1\n0\n1\n1\n2\n3\n3\n1\n",
            "1\n1\n0\n11\n22\n2\n11\n1\n",
            "2\n1\n1\n0\n1\n"
        ),
        10_000_000,
    );
}

#[test]
fn hashmap_collision_deletion_and_reinsertion_stress_three_way_parity() {
    parity(
        r#"use std::collections as c

fn main() -> i64 ! IO {
    pool p = StackPool::fixed(32768)
    let cap = 32
    let mut m = match c::hash_map[i64, i64](mut p, cap) { Ok(x) => x, Err(_) => return 1 }

    // Fill 30/32 slots to force long colliding probe chains and wrap-around.
    for i in 0..30 {
        if !m.insert(i * 17 + 3, i * 100 + 1) {
            return 2
        }
    }
    println(m.len())

    // Update existing keys in place without increasing len.
    for i in 0..30 {
        if i % 3 == 0 {
            if !m.insert(i * 17 + 3, i * 100 + 7) {
                return 3
            }
        }
    }
    println(m.len())

    // Delete every even-indexed key, stressing backward-shift across wrapped clusters.
    let mut removed_sum = 0
    for i in 0..30 {
        if i % 2 == 0 {
            match m.remove(i * 17 + 3) {
                Some(v) => {
                    removed_sum += v
                },
                None => return 4,
            }
        }
    }
    println(m.len())
    println(removed_sum)

    // Verify every odd key still resolves accurately and every deleted even key is absent.
    for i in 0..30 {
        let key = i * 17 + 3
        if i % 2 == 0 {
            if m.contains_key(key) {
                return 5
            }
        } else {
            let expected = if i % 3 == 0 { i * 100 + 7 } else { i * 100 + 1 }
            match m.get(key) {
                Some(v) => {
                    if v != expected {
                        return 6
                    }
                },
                None => return 7,
            }
        }
    }

    // Reinsert 17 new keys to reach 32/32 full capacity, then reject overflow.
    for j in 0..17 {
        if !m.insert(1000 + j * 31, j + 500) {
            return 8
        }
    }
    println(m.len())
    println(m.insert(99999, 1))

    // Remove half of the reinserted keys, reinsert old keys, and hash slot order deterministically.
    for j in 0..10 {
        match m.remove(1000 + j * 31) {
            Some(_) => {},
            None => return 9,
        }
    }
    for i in 0..10 {
        if !m.insert(i * 34 + 3, i + 9000) {
            return 10
        }
    }
    println(m.len())

    // Deterministic slot-order digest must match bit-for-bit across MIR, Cranelift, LLVM -O3.
    let mut digest = 0
    for slot in 0..cap {
        match m.entry(slot) {
            Some(pair) => {
                let (k, v) = pair
                digest = digest *% 131 +% (slot + 1) *% (k +% v)
            },
            None => {},
        }
    }
    println(digest)
    0
}"#,
        "30\n30\n15\n21045\n32\n0\n32\n-9151349135720720804\n",
        20_000_000,
    );
}

#[test]
fn slice_sort_512_elements_and_effect_polymorphic_combinators_three_way_parity() {
    parity(
        r#"use std::slice

fn find_i64(xs: Slice[i64], key: i64) -> i64
  ens -1 <= ret && ret < xs.len
{
    slice::find[i64](xs, key)
}

fn main() -> i64 ! IO {
    pool p = StackPool::fixed(32768)
    let n = 512
    let mut xs = match p.try_alloc_slice[i64](n, 0) { Ok(s) => s, Err(_) => return 1 }

    // Deterministic pseudo-random input with negatives and duplicates (512 elements).
    let mut state = 1234567
    let mut expected_sum = 0
    for i in 0..n {
        state = (state *% 1103515245 +% 12345) % 1000003
        let val = (state % 401) - 200
        let _ = core::set(mut xs, i, val)
        expected_sum += val
    }
    println(slice::is_sorted[i64](xs))
    slice::sort[i64](mut xs)
    println(slice::is_sorted[i64](xs))

    // Verify sum preserved via fold, endpoints, and binary_search / find / contains.
    let sorted_sum = slice::fold[i64, i64](xs, 0, |acc, x| acc + x)
    println(sorted_sum == expected_sum)
    let first = match core::get(xs, 0) { Some(v) => v, None => return 2 }
    let mid = match core::get(xs, 256) { Some(v) => v, None => return 3 }
    let last = match core::get(xs, 511) { Some(v) => v, None => return 4 }
    println(first)
    println(mid)
    println(last)
    let found_mid = slice::binary_search[i64](xs, mid)
    println(found_mid >= 0 && match core::get(xs, found_mid) { Some(v) => v == mid, None => false })
    println(find_i64(xs, first))
    println(slice::contains[i64](xs, last))
    println(slice::contains[i64](xs, 999999))

    // Reverse sorted 512 elements, then re-sort (adversarial input for naive quicksort).
    slice::reverse[i64](mut xs)
    println(slice::is_sorted[i64](xs))
    println(match core::get(xs, 0) { Some(v) => v == last, None => false })
    println(match core::get(xs, 511) { Some(v) => v == first, None => false })
    slice::sort[i64](mut xs)
    println(slice::is_sorted[i64](xs))
    println(match core::get(xs, 0) { Some(v) => v == first, None => false })

    // Tiny slice (<= 16) and explicit insertion_sort.
    let mut tiny: Slice[i64] = [9, -1, 4, 4, 0, 2, -5, 3]
    slice::insertion_sort[i64](mut tiny)
    println(slice::is_sorted[i64](tiny))
    println(find_i64(tiny, 4))

    // Effect-polymorphic fold/any/all with capturing ! IO closures & short-circuiting.
    let sample: Slice[i64] = [2, 4, 6, 7, 8]
    let mut visited_any = 0
    let has_odd = slice::any[i64, !IO](sample, |x| {
        visited_any += 1
        println(x)
        x % 2 != 0
    })
    println(has_odd)
    println(visited_any)

    let mut visited_all = 0
    let all_even = slice::all[i64, !IO](sample, |x| {
        visited_all += 1
        x % 2 == 0
    })
    println(all_even)
    println(visited_all)

    let mut acc_calls = 0
    let folded = slice::fold[i64, i64, !IO](sample, 100, |acc, x| {
        acc_calls += 1
        acc + x
    })
    println(folded)
    println(acc_calls)
    0
}"#,
        concat!(
            "0\n1\n1\n-200\n7\n199\n1\n0\n1\n0\n",
            "0\n1\n1\n1\n1\n",
            "1\n5\n",
            "2\n4\n6\n7\n1\n4\n",
            "0\n4\n",
            "127\n5\n"
        ),
        50_000_000,
    );
}

#[test]
fn math_ieee754_edges_and_verified_integers_three_way_parity() {
    parity(
        r#"use std::math

fn run_clamps() ! IO {
    println(math::min_i64(-10, 4))
    println(math::max_i64(-10, 4))
    println(math::clamp_i64(-100, -5, 5))
    println(math::clamp_i64(100, -5, 5))
}

fn run_abs_and_gcd() ! IO {
    println(math::clamp_i64(2, -5, 5))
    println(math::abs_i64(-9223372036854775807))
    println(math::gcd(1071, 462))
    println(math::gcd(-1071, 462))
    println(math::gcd(0, -19))
    println(math::gcd(0, 0))
}

fn main() -> i64 ! IO {
    let pos_zero = 0.0
    let neg_zero = core::from_bits(i64::MIN)
    let pos_inf = core::from_bits(9218868437227405312)
    let neg_inf = core::from_bits(9218868437227405312 +% i64::MIN)
    let nan_a = core::from_bits(9218868437227405313)
    let nan_b = core::from_bits(-1)
    let pos_sub = core::from_bits(1)
    let neg_sub = core::from_bits(i64::MIN +% 1)
    let below_half = core::from_bits(4602678819172646911)
    let big_half = 4503599627370495.5
    let big_int = 4503599627370496.0

    // Signed zero preservation
    println(core::bits(math::floor(pos_zero)))
    println(core::bits(math::floor(neg_zero)))
    println(core::bits(math::ceil(neg_zero)))
    println(core::bits(math::trunc(neg_zero)))
    println(core::bits(math::round(neg_zero)))

    // Canonical NaN across distinct NaN payloads
    println(core::bits(math::floor(nan_a)))
    println(core::bits(math::ceil(nan_b)))
    println(core::bits(math::trunc(nan_a)))
    println(core::bits(math::round(nan_b)))
    println(core::bits(math::clamp(nan_a, 0.0, 1.0)))
    println(core::bits(math::clamp(0.5, nan_b, 1.0)))
    println(core::bits(math::clamp(0.5, 0.0, nan_a)))
    println(core::bits(math::signum(nan_b)))

    // Infinities and subnormals
    println(core::bits(math::floor(pos_inf)))
    println(core::bits(math::ceil(neg_inf)))
    println(core::bits(math::trunc(pos_inf)))
    println(core::bits(math::round(neg_inf)))
    println(core::bits(math::floor(pos_sub)))
    println(math::floor(neg_sub))
    println(math::ceil(pos_sub))
    println(core::bits(math::ceil(neg_sub)))
    println(core::bits(math::trunc(neg_sub)))
    println(core::bits(math::round(neg_sub)))

    // Halfway & just-below-half & 2^52 carry edges
    println(core::bits(math::round(below_half)))
    println(core::bits(math::round(-below_half)))
    println(math::round(0.5))
    println(math::round(-0.5))
    println(math::round(1.5))
    println(math::round(-1.5))
    println(math::round(2.5))
    println(math::round(-2.5))
    println(math::round(big_half) == big_int)
    println(math::round(-big_half) == -big_int)
    println(math::floor(big_half) == 4503599627370495.0)
    println(math::ceil(big_half) == big_int)
    println(math::trunc(big_int) == big_int)

    // clamp and signum edges
    println(core::bits(math::clamp(neg_zero, 0.0, 1.0)))
    println(core::bits(math::clamp(neg_zero, -1.0, 1.0)))
    println(math::clamp(-5.5, -2.0, 3.0))
    println(math::clamp(7.5, -2.0, 3.0))
    println(math::signum(pos_zero))
    println(math::signum(neg_zero))
    println(math::signum(pos_sub))
    println(math::signum(neg_sub))
    println(math::signum(pos_inf))
    println(math::signum(neg_inf))

    run_clamps()
    run_abs_and_gcd()
    0
}"#,
        concat!(
            "0\n-9223372036854775808\n-9223372036854775808\n-9223372036854775808\n-9223372036854775808\n",
            "9221120237041090560\n9221120237041090560\n9221120237041090560\n9221120237041090560\n",
            "9221120237041090560\n9221120237041090560\n9221120237041090560\n9221120237041090560\n",
            "9218868437227405312\n-4503599627370496\n9218868437227405312\n-4503599627370496\n",
            "0\n-1\n1\n-9223372036854775808\n-9223372036854775808\n-9223372036854775808\n",
            "0\n-9223372036854775808\n1\n-1\n2\n-2\n3\n-3\n1\n1\n1\n1\n1\n",
            "0\n-9223372036854775808\n-2\n3\n1\n-1\n1\n-1\n1\n-1\n",
            "-10\n4\n-5\n5\n2\n9223372036854775807\n21\n21\n19\n0\n"
        ),
        10_000_000,
    );
}

#[test]
fn slice_combinators_enforce_async_effect_polymorphism_statically() {
    let p = Project::new();
    for bad in [
        "use std::slice\nfn later(a: i64, x: i64) -> i64 ! Async { a + x }\nfn main() { let xs: Slice[i64] = [1, 2]\n let _ = slice::fold[i64, i64](xs, 0, |a, x| later(a, x)) }",
        "use std::slice\nfn later(x: i64) -> bool ! Async { x > 0 }\nfn main() { let xs: Slice[i64] = [1, 2]\n let _ = slice::any[i64](xs, |x| later(x)) }",
        "use std::slice\nfn later(x: i64) -> bool ! Async { x > 0 }\nfn main() { let xs: Slice[i64] = [1, 2]\n let _ = slice::all[i64](xs, |x| later(x)) }",
    ] {
        p.write("test.tr", bad);
        let out = p.cmd(&["check", "test.tr"]);
        let report = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !out.status.success() && report.contains("Async"),
            "expected Async effect error for:\n{bad}\ngot:\n{report}"
        );
    }

    // Instantiating fold/any/all with [!Async] inside an `! Async` function is accepted.
    p.write(
        "async_ok.tr",
        r#"use std::slice
fn step(a: i64, x: i64) -> i64 ! Async { a + x }
fn pred(x: i64) -> bool ! Async { x > 0 }
fn run(xs: Slice[i64]) -> i64 ! Async {
    let s = slice::fold[i64, i64, !Async](xs, 0, |a, x| step(a, x).await)
    let _ = slice::any[i64, !Async](xs, |x| pred(x).await)
    let _ = slice::all[i64, !Async](xs, |x| pred(x).await)
    s
}
fn main() {}"#,
    );
    success(p.cmd(&["check", "async_ok.tr"]));
}

#[test]
fn stdlib_contracts_verify_strict_with_and_without_cvc5() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let files = [
        repo_root.join("std/collections.tr"),
        repo_root.join("std/slice.tr"),
        repo_root.join("std/math.tr"),
    ];
    let file_strs: Vec<String> = files
        .iter()
        .map(|f| f.to_string_lossy().into_owned())
        .collect();
    let mut args = vec!["verify", "--strict", "--json"];
    for s in &file_strs {
        args.push(s.as_str());
    }

    let p = Project::new();
    let with_cvc5 = success(p.cmd(&args));
    let tier0_only = success(p.cmd_tier0(&args));

    for (label, json) in [("default", &with_cvc5), ("tier0", &tier0_only)] {
        for sym in [
            "std__collections__next_slot",
            "std__collections__truncate_target",
            "std__collections__Vec::len",
            "std__collections__RingBuf::len",
            "std__collections__HashMap::len",
            "std__slice__split_point",
            "std__slice__find",
            "std__math__min_i64",
            "std__math__max_i64",
            "std__math__clamp_i64",
            "std__math__abs_i64",
            "std__math__gcd",
        ] {
            assert!(json.contains(sym), "{label}: missing verified symbol {sym}");
        }
        assert!(
            !json.contains("\"status\": \"unknown\"") && !json.contains("\"status\": \"refuted\""),
            "{label}: unexpected non-proven status in stdlib verification:\n{json}"
        );
    }

    // Verify a client module calling all three upgraded stdlib modules, including contract specialization.
    p.write(
        "src/main.tr",
        r#"use std::collections as c
use std::slice
use std::math

fn bounded_clamp(x: i64) -> i64
  ens ret >= 0 && ret <= 5
{
    math::clamp_i64(x, 0, 5)
}

fn find_bounded(xs: Slice[i64], key: i64) -> i64
  ens -1 <= ret && ret < xs.len
{
    slice::find[i64](xs, key)
}

fn main() -> i64 {
    pool p = StackPool::fixed(4096)
    let mut v = match c::vector[i64](mut p, 4) { Ok(x) => x, Err(_) => return 1 }
    let _ = v.push(bounded_clamp(10))
    let _ = v.push(bounded_clamp(-3))
    let _ = v.push(math::min_i64(7, 3))
    let mut s = match v.as_slice(mut p) { Ok(x) => x, Err(_) => return 2 }
    slice::sort[i64](mut s)
    let idx = find_bounded(s, 3)
    if idx >= 0 && v.len() == 3 {
        0
    } else {
        1
    }
}"#,
    );
    success(p.cmd(&["verify", "--strict", "src/main.tr"]));
    success(p.cmd_tier0(&["verify", "--strict", "src/main.tr"]));

    // Violating clamp_i64 `req lo <= hi` or abs_i64 `req x > i64::MIN` must be refuted.
    for bad_src in [
        "use std::math\nfn bad() -> i64 { math::clamp_i64(0, 5, 1) }\nfn main() -> i64 { bad() }",
        "use std::math\nfn bad() -> i64 { math::abs_i64(-9223372036854775807 - 1) }\nfn main() -> i64 { bad() }",
    ] {
        p.write("src/bad.tr", bad_src);
        assert!(
            !p.cmd(&["verify", "--strict", "src/bad.tr"])
                .status
                .success(),
            "expected strict verification failure for:\n{bad_src}"
        );
        assert!(
            !p.cmd_tier0(&["verify", "--strict", "src/bad.tr"])
                .status
                .success(),
            "expected Tier 0 strict verification failure for:\n{bad_src}"
        );
    }
}
