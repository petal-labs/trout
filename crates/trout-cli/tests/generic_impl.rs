use std::{collections::BTreeMap, fs, process::Command};
use trout_check::{CheckOptions, VerifierPolicy, check_workspace};
use trout_mir::{interp::run_mir_main, lower_to_mir};
use trout_syntax::{ALL_KEYWORDS, format_file, parse_source};
use trout_verify::verify_workspace;

const PROGRAM: &str = r#"
use std::slice
use std::collections as coll

struct Boxed[A] { value: A }
impl[T] Boxed[T] {
    fn value(self) -> T { self.value }
    fn replace(mut self, next: T) -> T {
        let old_value = self.value
        self.value = next
        old_value
    }
    fn take(move self) -> T { self.value }
    fn tag[U](self) -> i64 { 9 }
    fn choose[U](self, xs: Slice[U]) -> Option[U] { core::get(xs, 0) }
}
spec Read { fn read(self) -> i64 }
struct Number { n: i64 }
impl Read for Number { fn read(self) -> i64 { self.n } }
spec Fetch { fn fetch(self) -> i64 }
impl[T: Read] Fetch for Boxed[T] { fn fetch(self) -> i64 { self.value.read() } }
struct Pair[A, B] { first: A, second: B }
impl[K, V] Pair[K, V] {
    fn second(self) -> V { self.second }
}
struct Buffer[A] @p { slots: Slice[A] }
impl[T] Buffer[T] {
    fn fill(mut self, value: T, mut p: @stack) ! Alloc(p) {
        self.slots = match p.try_alloc_slice[T](2, value) { Ok(xs) => xs, Err(_) => return }
    }
    fn first(self) -> Option[T] { core::get(self.slots, 0) }
}
fn first[T](xs: Slice[T]) -> Option[T] { core::get(xs, 0) }
fn unwrap[T](p: Pair[i64, Boxed[T]]) -> T { p.second.take() }
fn echo[T](x: T) -> T { x }
fn count(mut n: i64) -> i64 { n += 1
    n }
fn right[T](a: i64, b: T) -> T { b }
fn main() -> i64 ! IO, Mem {
    let mut box: Boxed[i64] = Boxed { value: 10 }
    println(box.replace(11))
    println(box.value())
    println(box.tag[u8]())
    let p: Pair[i64, Boxed[f64]] = Pair { first: 0, second: Boxed { value: 3.5 } }
    println(unwrap(p))
    println(p.second().take())
    let mut nested: Pair[i64, Boxed[i64]] = Pair { first: 8, second: Boxed { value: 4 } }
    let _ = nested.second.replace(15)
    println(nested.second.take())
    let xs: Slice[f64] = [1.5, 4.5]
    println(match first(xs) { Some(x) => x, None => return 1 })
    println(match first[f64](xs) { Some(x) => x, None => return 1 })
    println(match box.choose(xs) { Some(x) => x, None => return 1 })
    println(match box.choose[f64](xs) { Some(x) => x, None => return 1 })
    println(echo("ok"))
    pool arena = StackPool::fixed(128)
    let initial: Slice[i64] = [1, 2]
    let mut buffer: Buffer[i64] = Buffer { slots: initial }
    buffer.fill(42, mut arena)
    println(match buffer.first() { Some(x) => x, None => return 1 })
    let mut n = 0
    println(right(count(mut n), count(mut n)))
    println(n)
    println(Boxed { value: count(mut n) }.value())
    println(n)
    let readable: Boxed[Number] = Boxed { value: Number { n: 7 } }
    println(readable.fetch())
    let mut nums: Slice[i64] = [3, 1, 2]
    slice::sort(mut nums)
    println(slice::binary_search(nums, 2))
    let mut v = match coll::vector[i64](mut arena, 2) { Ok(v) => v, Err(_) => return 1 }
    println(coll::push(mut v, 20))
    println(match coll::pop(mut v) { Some(x) => x, None => return 1 })
    0
}
"#;

#[test]
fn format_generic_impl_headers_idempotently() {
    let src = "impl [ T : Read ] Read for Boxed[T] { fn read(self)->T { self.value } }
               impl [K,V] Pair[K,V] { fn second(self) -> V { self.second } }";
    let canonical = format_file(&parse_source(src).unwrap());
    assert!(canonical.contains("impl[T: Read] Read for Boxed[T]"));
    assert!(canonical.contains("impl[K, V] Pair[K, V]"));
    assert_eq!(format_file(&parse_source(&canonical).unwrap()), canonical);
    assert_eq!(ALL_KEYWORDS.len(), 40);
}

#[test]
fn receiver_and_value_arguments_specialize_on_all_backends() {
    let dir = std::env::temp_dir().join(format!("trout_generic_impl_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let source = dir.join("main.tr");
    fs::write(&source, PROGRAM).unwrap();
    fs::write(
        dir.join("trout.toml"),
        "[package]\nname = \"generic_impl\"\nentry = \"main.tr\"\n",
    )
    .unwrap();
    let project = trout_check::resolve_project(&dir).unwrap();
    let files: Vec<_> = project.files.into_iter().map(|(_, _, file)| file).collect();
    let checked = check_workspace(&files, &[], CheckOptions::default());
    assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
    let mir = lower_to_mir("generic_impl", &files, &BTreeMap::new()).unwrap();
    let output = run_mir_main(&mir, 1_000_000).unwrap();
    assert_eq!(output.ret_i64, 0);
    assert_eq!(
        output.stdout_bytes,
        b"10\n11\n9\n3.5\n3.5\n15\n1.5\n1.5\n1.5\n1.5\nok\n42\n2\n2\n3\n3\n7\n1\n1\n20\n"
    );

    for backend in ["cranelift", "llvm"] {
        let exe = dir.join(backend);
        let build = Command::new(env!("CARGO_BIN_EXE_trout"))
            .args(["build", "--bin", "--backend", backend, "-o"])
            .arg(&exe)
            .arg(&source)
            .output()
            .unwrap();
        assert!(
            build.status.success(),
            "{backend}: {}",
            String::from_utf8_lossy(&build.stderr)
        );
        let run = Command::new(exe).output().unwrap();
        assert_eq!(run.status.code(), Some(0));
        assert_eq!(run.stdout, output.stdout_bytes, "{backend}");
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn user_box_keeps_its_generic_layout_in_mir() {
    let src = r#"
        enum Msg { Ping }
        struct Box[T] { items: i64, last: Option[T] }
        fn bump[T](b: Box[T]) -> i64 { b.items + 1 }
        fn make() -> Box[Msg] { Box { items: 41, last: Some(Ping) } }
        fn main() -> i64 { let b: Box[Msg] = make()
            bump(b) }
    "#;
    let ast = parse_source(src).unwrap();
    let mir = lower_to_mir("box", &[ast], &BTreeMap::new()).unwrap();
    assert_eq!(run_mir_main(&mir, 1000).unwrap().ret_i64, 42);
}

#[test]
fn ambiguous_and_conflicting_arguments_are_diagnosed_at_the_call() {
    for (decl, call, message) in [
        (
            "fn fresh[T]() -> i64 { 1 }",
            "fresh()",
            "cannot infer type parameter `T`",
        ),
        (
            "fn same[T](a: T, b: T) -> i64 { 1 }",
            "same(1, true)",
            "conflicting types",
        ),
        (
            "fn same[T](a: T) -> i64 { 1 }",
            "same[i64, f64](1)",
            "explicit type arguments",
        ),
        (
            "struct B[T] { x: T } impl[A] B[A] { fn fresh[U](self) -> i64 { 1 } }",
            "{ let b: B[i64] = B { x: 1 }\n b.fresh() }",
            "cannot infer type parameter `U`",
        ),
        (
            "spec Read { fn read(self) -> i64 } struct B[T] { x: T } impl[T: Read] B[T] { fn number(self) -> i64 { 2 } }",
            "{ let b: B[i64] = B { x: 0 }\n b.number() }",
            "does not implement `Read`",
        ),
    ] {
        let src = format!("{decl}\nfn main() -> i64 {{ {call} }}");
        let file = parse_source(&src).unwrap();
        let out = check_workspace(std::slice::from_ref(&file), &[], CheckOptions::default());
        assert!(
            out.diagnostics.iter().any(|d| d.message.contains(message)),
            "{src}: {:?}",
            out.diagnostics
        );
        let error = lower_to_mir("bad", &[file], &BTreeMap::new()).unwrap_err();
        assert!(error.message.contains(message), "{src}: {}", error.message);
    }
}

#[test]
fn implicit_receiver_obeys_mvs_and_pool_effect_checks() {
    let decl = "struct Cell[T] @p { val: T }
        impl[T] Cell[T] {
            fn copy(mut self, other: Cell[T]) { self.val = other.val }
            fn allocate(self, mut p: @stack) ! Alloc(p) { let _ = p.alloc_slice[T](1, self.val) }
            fn log(self) ! IO { println(1) }
        }";
    for (f, code) in [
        ("fn bad(mut c: Cell[i64]) { c.copy(c) }", "E0304"),
        (
            "fn bad(c: Cell[i64], p: @stack) ! Alloc(p) { c.allocate(mut p) }",
            "E0310",
        ),
        (
            "fn bad(c: Cell[i64], mut p: @stack) { c.allocate(mut p) }",
            "E0311",
        ),
        ("fn bad(c: Cell[i64]) { c.log() }", "E0316"),
    ] {
        let file = parse_source(&format!("{decl}\n{f}")).unwrap();
        let out = check_workspace(&[file], &[], CheckOptions::default());
        assert!(
            out.diagnostics.iter().any(|d| d.code == code),
            "{f}: {:?}",
            out.diagnostics
        );
    }
}

#[test]
fn mutable_receiver_cannot_retain_an_inner_pool() {
    let source = "struct Buffer[T] @p { slots: Slice[T] }
        impl[T] Buffer[T] { fn store(mut self, xs: Slice[T]) { self.slots = xs } }
        fn bad(mut out: Buffer[f64]) {
            pool inner = StackPool::fixed(128)
            let xs = match inner.try_alloc_slice[f64](2, 1.5) { Ok(s) => s, Err(_) => return }
            out.store(xs)
        }";
    let error =
        lower_to_mir("region", &[parse_source(source).unwrap()], &BTreeMap::new()).unwrap_err();
    assert!(
        error.message.contains("escapes its owner's lexical scope"),
        "{}",
        error.message
    );
}

#[test]
fn contracts_are_checked_at_generic_method_call_sites() {
    let src = "struct Boxed[T] { value: T }
        impl[T] Boxed[T] {
            fn identity(self, x: T, n: i64) -> T req n > 0 ens ret == x { x }
        }
        fn use_it(b: Boxed[i64]) -> i64 ens ret == 7 { b.identity(7, 1) }";
    let verify = |source: &str| {
        verify_workspace(
            &[parse_source(source).unwrap()],
            &[],
            &VerifierPolicy::default(),
        )
    };
    let good = verify(src);
    assert!(good.iter().all(|r| r.overall.is_proven()), "{good:?}");
    let caller = good.iter().find(|r| r.symbol == "use_it").unwrap();
    for kind in ["call_precondition", "specialized_contract"] {
        assert!(
            caller
                .obligations
                .iter()
                .any(|o| o.kind == kind && o.status.is_proven())
        );
    }

    let bad_call = verify(&src.replace("identity(7, 1)", "identity(7, 0)"));
    let caller = bad_call.iter().find(|r| r.symbol == "use_it").unwrap();
    assert!(
        caller
            .obligations
            .iter()
            .any(|o| o.kind == "call_precondition" && o.status.tag() == "refuted"),
        "{caller:?}"
    );

    let bad_contract = verify(&src.replace("ens ret == x", "ens ret == 0"));
    let method = bad_contract
        .iter()
        .find(|r| r.symbol == "Boxed::identity")
        .unwrap();
    assert_eq!(method.overall.tag(), "refuted", "{method:?}");
    let caller = bad_contract.iter().find(|r| r.symbol == "use_it").unwrap();
    assert!(
        caller
            .obligations
            .iter()
            .any(|o| o.kind == "specialized_contract" && !o.status.is_proven())
    );
}

#[test]
fn getter_postcondition_is_specialized_from_the_receiver_alone() {
    let source = "struct Boxed[T] { value: T }
        impl[T] Boxed[T] { fn get(self) -> T ens ret == self.value { self.value } }
        fn read(b: Boxed[i64]) -> i64 ens ret == b.value { b.get() }";
    for (program, valid) in [
        (source.replace("ret == b.value", "ret != b.value"), false),
        (source.to_owned(), true),
    ] {
        let reports = verify_workspace(
            &[parse_source(&program).unwrap()],
            &[],
            &VerifierPolicy::default(),
        );
        let caller = reports.iter().find(|r| r.symbol == "read").unwrap();
        assert_eq!(caller.overall.is_proven(), valid, "{caller:?}");
        assert!(
            caller
                .obligations
                .iter()
                .any(|o| o.kind == "specialized_contract"),
            "{caller:?}"
        );
    }
}

#[test]
fn explicit_method_arguments_specialize_contracts_independently_of_the_receiver() {
    let src = "struct Boxed[T] { value: T }
        impl[T] Boxed[T] { fn identity[U](self, x: U) -> U ens ret == x { x } }
        fn read(b: Boxed[f64], n: i64) -> i64 ens ret == n { b.identity[i64](n) }";
    for (source, valid) in [
        (src.to_owned(), true),
        (src.replace("identity[i64](n)", "identity[f64](n)"), false),
    ] {
        let reports = verify_workspace(
            &[parse_source(&source).unwrap()],
            &[],
            &VerifierPolicy::default(),
        );
        let caller = reports.iter().find(|r| r.symbol == "read").unwrap();
        assert_eq!(caller.overall.is_proven(), valid, "{caller:?}");
    }
}
