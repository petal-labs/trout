use std::{collections::BTreeMap, fs, process::Command};
use trout_mir::{interp::run_mir_main, lower_to_mir};
use trout_syntax::parse_source;

fn differential(name: &str, src: &str, lines: &[&str]) {
    differential_bytes(name, src, (lines.join("\n") + "\n").as_bytes());
}

fn differential_bytes(name: &str, src: &str, expected: &[u8]) {
    let ast = parse_source(src).unwrap();
    let mir = lower_to_mir(name, &[ast], &BTreeMap::new()).unwrap();
    let result = run_mir_main(&mir, 1_000_000).unwrap();
    assert_eq!(result.ret_i64, 0);
    assert_eq!(result.stdout_bytes, expected);
    let dir = std::env::temp_dir().join(format!("trout_{name}_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("main.tr");
    fs::write(&file, src).unwrap();
    for backend in ["cranelift", "llvm"] {
        let binary = dir.join(backend);
        let build = Command::new(env!("CARGO_BIN_EXE_trout"))
            .args(["build", "--bin", "--backend", backend, "-o"])
            .arg(&binary)
            .arg(&file)
            .output()
            .unwrap();
        assert!(
            build.status.success(),
            "{backend}: {}",
            String::from_utf8_lossy(&build.stderr)
        );
        let run = Command::new(binary).output().unwrap();
        assert!(run.status.success(), "{backend}: {run:?}");
        assert_eq!(run.stdout, expected);
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn packed_bytes_and_validated_utf8_match_on_all_backends() {
    differential(
        "packed",
        include_str!("fixtures/packed.tr"),
        &["é🐟", "0", "é🐟", "1", "32"],
    );
}

#[test]
fn typed_pool_values_handles_and_marks_match_on_all_backends() {
    differential(
        "typed_pools",
        include_str!("fixtures/typed_pools.tr"),
        &["2.5", "1", "7", "0", "2.5", "1", "1"],
    );
}

#[test]
fn virtual_memory_and_disjoint_shared_chunks_match_on_all_backends() {
    differential(
        "virtual_shared",
        include_str!("fixtures/virtual_shared.tr"),
        &["0", "21", "AAAAAAAA", "BBBBBBBB", "1"],
    );
}

#[test]
fn string_construction_requires_validation_at_every_typed_boundary() {
    for source in [
        "fn bad(b: Bytes) -> Str { b }",
        "fn bad(b: Bytes) -> Str { let s: Str = b\n s }",
        "fn bad(b: Bytes) -> Result[Str, PoolFull] { Ok(b) }",
        "fn bad(s: Str) -> i64 { let mut b: Bytes = s\n b[0] = 255\n 0 }",
        "fn bad(s: Str) -> i64 { s[0] = 255\n 0 }",
    ] {
        let result = lower_to_mir("bad", &[parse_source(source).unwrap()], &BTreeMap::new());
        assert!(result.is_err(), "accepted {source}");
    }
}

#[test]
fn a_reserved_pool_can_return_to_its_owner() {
    differential(
        "owned_pool",
        "fn make(n: i64) -> Result[ArenaPool[f64], PoolFull] ! Mem {
        ArenaPool::try_reserve[f64](n)
    }
    fn main() -> i64 ! IO, Mem {
        let mut p = match make(2) { Ok(v) => v, Err(_) => return 1 }
        let h = match p.try_push(3.25) { Ok(h) => h, Err(_) => return 2 }
        println(match p.get(h) { Some(v) => v, None => 0.0 })
        0
    }",
        &["3.25"],
    );
}

#[test]
fn generic_slice_spans_preserve_layout_capacity_and_pool_identity() {
    differential(
        "pool_spans",
        "struct Pair { a: i64, b: f64 }
    fn main() -> i64 ! IO {
        let pairs: Slice[Pair] = [Pair { a: 7, b: 1.5 }, Pair { a: 8, b: 2.5 }]
        let mut p = SlicePool::fixed[Pair](2)
        let mut q = SlicePool::fixed[Pair](2)
        let mark = p.mark()
        let span = match p.try_push_slice(pairs) { Ok(s) => s, Err(_) => return 1 }
        let items = match p.get_span(span) { Some(x) => x, None => return 2 }
        let last = items[1]
        println(last.b)
        println(match q.get_span(span) { Some(_) => 0, None => 1 })
        println(match p.try_push_slice(pairs) { Ok(_) => 0, Err(_) => 1 })
        p.rollback_to(mark)
        println(match p.get_span(span) { Some(_) => 0, None => 1 })
        let bytes: Slice[u8] = [255, 128, 0]
        let mut packed = SlicePool::fixed[u8](3)
        let h = match packed.try_push_slice(bytes) { Ok(s) => s, Err(_) => return 3 }
        let copied = match packed.get_span(h) { Some(x) => x, None => return 4 }
        println(copied[0] + (copied[1] as i64))
        0
    }",
        &["2.5", "1", "1", "1", "383"],
    );
}

#[test]
fn verified_generic_calls_reach_native_codegen() {
    differential(
        "generic_method",
        "struct Pick { tag: i64 }
    impl Pick { fn identity[T](self, x: T) -> T ens ret == x { x } }
    fn id[T](x: T) -> T ens ret == x { x }
    fn select(p: Pick, n: i64) -> i64 ens ret == n { p.identity[i64](id[i64](n)) }
    fn main() -> i64 ! IO {
        let p = Pick { tag: 1 }
        println(select(p, 56))
        0
    }",
        &["56"],
    );
}

#[test]
fn pool_backed_values_cannot_outlive_their_owner() {
    for source in [
        "fn bad() -> ArenaPool[i64] { ArenaPool::fixed[i64](1) }",
        "fn bad() -> Result[Bytes, PoolFull] ! Mem { pool p = StackPool::virtual(64)\n Bytes::try_alloc(mut p, 1, 0) }",
        "fn bad(mut dst: Bytes) ! Mem { pool p = StackPool::virtual(64)\n dst = match Bytes::try_alloc(mut p, 1, 0) { Ok(x) => x, Err(_) => return } }",
        "fn bad(mut dst: Bytes) { let mut out = dst\n { pool p = StackPool::fixed(64)\n out = match Bytes::try_alloc(mut p, 1, 0) { Ok(x) => x, Err(_) => return } } }",
    ] {
        let result = lower_to_mir("region", &[parse_source(source).unwrap()], &BTreeMap::new());
        assert!(result.is_err(), "accepted escaping storage: {source}");
    }
}

#[test]
fn mut_arguments_preserve_the_concrete_view_type() {
    let src = "fn write(mut bytes: Bytes) { bytes[0] = 255 }
    fn bad(mut text: Str) { write(mut text) }";
    assert!(lower_to_mir("types", &[parse_source(src).unwrap()], &BTreeMap::new()).is_err());
}

#[test]
fn stack_reservations_are_fallible_and_lexically_scoped() {
    differential(
        "reserved_stack",
        "fn main() -> i64 ! IO, Mem {
           for i in 0..3 {
             pool scoped = StackPool::virtual(4096)
             if i == 1 { continue }
             println(scoped.remaining())
           }
           let mut p = match StackPool::try_reserve(96) { Ok(v) => v, Err(_) => return 1 }
           println(p.remaining())
           println(match StackPool::try_reserve(-1) { Ok(_) => 0, Err(_) => 1 })
           0
        }",
        &["4096", "4096", "96", "1"],
    );
}

#[test]
fn utf8_boundaries_and_binary_output_are_bit_exact() {
    use std::{fmt::Write as _, io::Write as _};
    let mut source = String::from(
        "fn classify(mut dst: @stack, b: Bytes) -> i64 ! Alloc(dst) {
        match Str::from_bytes(mut dst, b) { Ok(s) => s.len, Err(e) => match e {
            Utf8Error::InvalidUtf8 => -1, Utf8Error::PoolFull => -2,
        } }
    }
    fn main() -> i64 ! IO {
        pool src = StackPool::fixed(512)
        pool dst = StackPool::fixed(512)
        pool small = StackPool::fixed(0)
    ",
    );
    let mut expected = Vec::new();
    for (i, bytes) in [
        &[][..],
        &[0],
        &[0xc0, 0xaf],
        &[0x80],
        &[0xed, 0xa0, 0x80],
        &[0xe2, 0x82],
        &[0xf4, 0x8f, 0xbf, 0xbf],
        &[0xf4, 0x90, 0x80, 0x80],
    ]
    .into_iter()
    .enumerate()
    {
        writeln!(source,"let mut b{i} = match Bytes::try_alloc(mut src, {}, 0) {{ Ok(x) => x, Err(_) => return 1 }}",bytes.len()).unwrap();
        for (j, byte) in bytes.iter().enumerate() {
            writeln!(source, "b{i}[{j}] = {byte}").unwrap();
        }
        writeln!(source, "println(b{i})\nprintln(classify(mut dst,b{i}))").unwrap();
        expected.extend_from_slice(bytes);
        let verdict = if std::str::from_utf8(bytes).is_ok() {
            bytes.len() as i64
        } else {
            -1
        };
        expected.push(b'\n');
        writeln!(expected, "{verdict}").unwrap();
    }
    source.push_str("println(classify(mut small,b0))\n0 }");
    expected.extend_from_slice(b"-2\n");
    differential_bytes("utf8_edges", &source, &expected);
}

#[test]
fn large_virtual_pools_touch_only_the_live_elements() {
    differential("sparse",
        "fn main() -> i64 ! IO, Mem {
            let mut s = match SlotPool::try_reserve[f64](67108864) { Ok(p) => p, Err(_) => return 1 }
            let h = match s.try_insert(7.5) { Ok(i) => i, Err(_) => return 2 }
            println(match s.get(h) { Some(v) => v, None => 0.0 })
            pool bytes = StackPool::virtual(1073741824)
            let x = match Bytes::try_alloc(mut bytes,1,255) { Ok(s) => s, Err(_) => return 3 }
            println(x[0])
            0
        }", &["7.5","255"]);
}

#[test]
fn failed_allocations_preserve_the_pool_full_variant() {
    differential(
        "pool_full_tag",
        "fn main() -> i64 ! IO {
        pool p = StackPool::fixed(0)
        let e = match Bytes::try_alloc(mut p, -1, 0) { Ok(_) => return 1, Err(e) => e }
        println(match e { PoolFull::PoolFull => 7 })
        let e = match fmt::concat(mut p, \"a\", \"b\") { Ok(_) => return 2, Err(e) => e }
        println(match e { PoolFull::PoolFull => 8 })
        0
    }",
        &["7", "8"],
    );
}

#[test]
fn child_pool_views_share_one_allocation_cursor() {
    differential(
        "chunk_cursor",
        "fn reserve(n:i64) -> Result[SharedChunk,PoolFull] ! Mem { StackPool::try_reserve(n) }
    fn fill(mut p: @stack) -> Result[Bytes, PoolFull] ! Alloc(p) {
        Bytes::try_alloc(mut p, 1, 66)
    }
    fn main() -> i64 ! IO, Mem {
        let mut shared = SharedPool::fixed(39)
        let mut child = match shared.try_chunk(34) { Ok(c) => c, Err(_) => return 1 }
        let mut view = child
        let first = match Bytes::try_alloc(mut child,1,65) { Ok(b) => b, Err(_) => return 2 }
        let second = match fill(mut view) { Ok(b) => b, Err(_) => return 3 }
        println(first)
        println(second)
        println(child.remaining())
        let mut tiny = match shared.try_chunk(5) { Ok(c) => c, Err(_) => return 4 }
        println(tiny.remaining())
        let mut empty = match shared.try_chunk(0) { Ok(c) => c, Err(_) => return 5 }
        println(empty.remaining())
        let mut reserved = match reserve(34) { Ok(c) => c, Err(_) => return 6 }
        let alias = reserved
        let _ = fill(mut reserved)
        println(alias.remaining())
        0
    }",
        &["A", "B", "0", "5", "0", "17"],
    );
}
