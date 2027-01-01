//! Import bindings retain the source declaration across package boundaries and CLI workflows.
use std::{fs, path::Path, process::Command};
use trout_check::{identity::IndexContext, resolve_project};
use trout_db::TroutDb;
use trout_llvm::NativeScratch;

fn write(root: &Path, path: &str, source: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, source).unwrap();
}

fn manifest(name: &str) -> String {
    format!("[package]\nname = \"{name}\"\nversion = \"1.0.0\"\nentry = \"src/main.tr\"\n")
}

#[test]
fn nominal_types_and_pool_boxes_coexist_across_modules() {
    let root = NativeScratch::create().unwrap();
    write(
        &root,
        "records.tr",
        r#"
        pub struct Box[T] { items: i64, last: Option[T] }
        pub fn make() -> Box[i64] { Box { items: 41, last: Some(5) } }
        pub fn bump[T](b: Box[T]) -> i64 { b.items + 1 }
        pub enum Slice { One(i64) }
        pub fn unwrap(s: Slice) -> i64 { match s { One(n) => n } }
    "#,
    );
    write(
        &root,
        "main.tr",
        r#"
        use records::Box as Record
        use records::Slice as Choice
        use records as r
        spec Counter { fn value(self) -> i64 }
        struct Number { n: i64 }
        impl Counter for Number { fn value(self) -> i64 { self.n } }
        fn boxed(mut p: @stack) -> Result[Box[dyn Counter] @p, PoolFull] ! Alloc(p) {
            p.try_alloc_box[dyn Counter](Number { n: 7 })
        }
        fn identity[T](x: T) -> T { x }
        fn main() ! IO {
            let b: Record[i64] = r::make()
            println(r::bump(b))
            pool p = StackPool::fixed(256)
            let c = match boxed(mut p) { Ok(x) => x, Err(_) => return }
            println(c.value())
            println(r::unwrap(identity[Choice](Choice::One(3))))
        }
    "#,
    );
    for args in [
        vec!["check"],
        vec!["run", "--backend", "cranelift"],
        vec!["run", "--release"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .current_dir(&*root)
            .env("TROUT_CACHE_DIR", root.join("cache"))
            .args(&args)
            .arg("main.tr")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        if args[0] == "run" {
            assert_eq!(
                String::from_utf8(out.stdout)
                    .unwrap()
                    .lines()
                    .collect::<Vec<_>>(),
                ["42", "7", "3"]
            );
        }
    }
}

#[test]
fn direct_and_dependency_imports_share_definition_ids_and_runtime_values() {
    let root = NativeScratch::create().unwrap();
    write(
        &root,
        "trout.toml",
        "[workspace]\nmembers = [\"app\", \"wire\"]\n",
    );
    write(&root, "wire/trout.toml", &manifest("wire"));
    write(
        &root,
        "app/trout.toml",
        &(manifest("app")
            + "[dependencies]\nremote = { package = \"wire\", path = \"../wire\" }\n"),
    );
    let imports =
        "use json::encode as j\nuse html as h\nuse json::Packet as P\nuse html::OFFSET as k\n";
    let main =
        "fn main() ! IO { println(j(P { n: 40 }))\n println(h::encode(h::Packet { n: 40 }) + k) }";
    let local = root.join("wire");
    write(&local, "src/main.tr", &format!("{imports}{main}"));
    for (module, offset) in [("json", 2), ("html", 3)] {
        write(
            &local,
            &format!("src/{module}.tr"),
            &format!(
                "pub struct Packet {{ pub n: i64 }}\npub const OFFSET: i64 = {offset}\npub fn encode(p: Packet) -> i64 {{ p.n + OFFSET }}\n"
            ),
        );
    }
    write(&local, "src/extra/mod.tr", "pub fn answer() -> i64 { 7 }\n");
    let remote = root.join("app");
    write(
        &remote,
        "src/main.tr",
        &format!(
            "use remote::extra::answer as only_consumer_uses_this\n{}{main}",
            imports.replace("use ", "use remote::")
        ),
    );
    let load = |dir: &Path| {
        let project = resolve_project(dir).unwrap();
        let ctx = IndexContext::project(&project).unwrap();
        let mut db = TroutDb::new();
        db.set_resolved_project(project);
        let aliases = &db.resolved_imports()[&dir.join("src/main.tr").canonicalize().unwrap()];
        let declaration = aliases["j"][0].declaration_id(&ctx).unwrap();
        assert_eq!(declaration.name.module.segments, ["json"]);
        assert_eq!(declaration.name.module.package.name, "wire");
        let file = dir.join("src/main.tr").canonicalize().unwrap();
        let source = fs::read_to_string(&file).unwrap();
        let start = source.find("j(P").unwrap();
        let bound = db
            .resolutions()
            .reference(
                &file,
                trout_syntax::Span {
                    start,
                    end: start + 1,
                },
            )
            .unwrap();
        assert_eq!(bound.declaration.declaration_id(&ctx).unwrap(), declaration);
        let index = db.declaration_index().unwrap();
        assert_eq!(
            index
                .get(index.find(&declaration.name).unwrap())
                .unwrap()
                .id,
            declaration
        );
        for args in [
            vec!["check", "--manifest", "trout.toml"],
            vec!["run", "--manifest", "trout.toml"],
        ] {
            let output = Command::new(env!("CARGO_BIN_EXE_trout"))
                .current_dir(dir)
                .env("TROUT_CACHE_DIR", root.join("cache"))
                .args(&args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            if args[0] == "run" {
                assert_eq!(
                    String::from_utf8_lossy(&output.stdout)
                        .lines()
                        .collect::<Vec<_>>(),
                    ["42", "46"]
                );
            }
        }
        declaration
    };
    assert_eq!(load(&local), load(&remote));
}

#[test]
fn unknown_qualifiers_never_borrow_a_free_function_or_its_contract() {
    let root = NativeScratch::create().unwrap();
    let common =
        "fn encode(n: i64) -> i64 req n >= 0 { n }\nfn apply(f: fn(i64) -> i64) -> i64 { f(1) }\n";
    for extra in [
        "fn main() -> i64 { jsno::encode(1) }",
        "fn main() -> i64 { apply(jsno::encode) }",
        "spec Client { fn read(n: i64) -> i64 req jsno::encode(n) >= 0 }",
        "fn main() -> i64 { jsno::absent(1) }",
    ] {
        write(&root, "main.tr", &format!("{common}{extra}"));
        for cmd in ["check", "verify"] {
            let out = Command::new(env!("CARGO_BIN_EXE_trout"))
                .args([cmd, "--strict", "--json", "main.tr"])
                .current_dir(&*root)
                .output()
                .unwrap();
            let json = String::from_utf8_lossy(&out.stdout);
            assert!(
                !out.status.success() && json.contains("E0319") && json.contains("jsno::"),
                "{cmd} {extra}: {json}"
            );
            if cmd == "verify" {
                assert!(json.contains("\"reports\": []"), "{json}");
            }
        }
    }
}

#[test]
fn diamond_and_toolchain_item_aliases_preserve_owners_and_diagnose_conflicts() {
    let root = NativeScratch::create().unwrap();
    write(&root, "trout.toml", &manifest("probe"));
    write(
        &root,
        "src/main.tr",
        "use left\nuse right\nuse std::math::is_nan as nan\nfn main() -> bool { nan(0.0) }",
    );
    write(
        &root,
        "src/left.tr",
        "use leaf::val as read\nfn left_val() -> i64 { read() }",
    );
    write(
        &root,
        "src/right.tr",
        "use leaf as l\nfn right_val() -> i64 { l::val() }",
    );
    write(&root, "src/leaf.tr", "pub fn val() -> i64 { 1 }");
    let project = resolve_project(&root).unwrap();
    assert_eq!(
        project
            .files
            .iter()
            .filter(|(p, _, _)| p.ends_with("leaf.tr"))
            .count(),
        1
    );
    let nan =
        &project.resolutions.imports()[&root.join("src/main.tr").canonicalize().unwrap()]["nan"][0];
    assert_eq!(
        nan.declaration_id(&IndexContext::project(&project).unwrap())
            .unwrap()
            .name
            .module
            .package
            .source,
        "toolchain"
    );
    for (src, expected) in [
        ("use left as l\nuse left as l", "duplicate import alias l"),
        ("use left as std", "reserved import alias std"),
        ("use leaf::missing", "unresolved module or item import"),
        ("use left::val", "unresolved module or item import"),
    ] {
        write(&root, "src/main.tr", src);
        let err = resolve_project(&root).unwrap_err();
        assert!(
            err.message.contains(expected) && err.message.contains("main.tr"),
            "{err}"
        );
    }
    write(&root, "src/main.tr", "use left");
    write(&root, "src/leaf.tr", "use left\npub fn val() -> i64 { 1 }");
    let err = resolve_project(&root).unwrap_err();
    assert!(
        err.code == "E0151" && err.message.contains("leaf.tr") && err.message.contains("left.tr"),
        "{err}"
    );
    write(&root, "src/leaf.tr", "pub fn val() -> i64 { 1 }");
    write(&root, "src/leaf/val.tr", "fn other() {}");
    write(&root, "src/main.tr", "use leaf::val as v");
    let err = resolve_project(&root).unwrap_err();
    assert!(
        err.message.contains("ambiguous")
            && err.message.contains("val.tr")
            && err.message.contains("leaf.tr"),
        "{err}"
    );
    write(&root, "src/leaf/mod.tr", "fn other() {}");
    let err = resolve_project(&root).unwrap_err();
    assert!(
        err.message.contains("competing module files") && err.message.contains("mod.tr"),
        "{err}"
    );
}

#[test]
fn file_aliases_have_separate_type_and_value_spaces_and_edits_are_atomic() {
    let mut db = TroutDb::new();
    let src = "use wire::Datum as Item\nuse sizes::width as Item\nfn count(v: Item) -> i64 { Item() + v.n }\nfn generic[Item](v: Item) -> Item { v }";
    db.set_files([
        ("main.tr".into(), src.into()),
        (
            "wire.tr".into(),
            "pub struct Datum { pub(package) n: i64 }".into(),
        ),
        ("sizes.tr".into(), "pub fn width() -> i64 { 5 }".into()),
    ])
    .unwrap();
    let targets = &db.resolved_imports()[Path::new("main.tr")]["Item"];
    assert_eq!(targets.len(), 2);
    assert!(db.check(Default::default()).diagnostics.is_empty());
    let before = db.workspace_fingerprint();
    assert!(
        db.set_file("main.tr", src.replace("sizes::width", "sizes::missing"))
            .is_err()
    );
    assert_eq!(db.workspace_fingerprint(), before);
    assert_eq!(db.resolved_imports()[Path::new("main.tr")]["Item"].len(), 2);
}

#[test]
fn a_module_alias_wins_in_expressions_and_cannot_export_a_private_dependency_item() {
    let root = NativeScratch::create().unwrap();
    write(
        &root,
        "app/trout.toml",
        &(manifest("app") + "[dependencies]\nweb = { package=\"wire\", path=\"../wire\" }\n"),
    );
    write(&root, "wire/trout.toml", &manifest("wire"));
    write(
        &root,
        "wire/src/main.tr",
        "pub fn count() -> i64 { 5 }\nfn hidden() -> i64 { 4 }",
    );
    write(&root, "app/src/local.tr", "pub fn count() -> i64 { 9 }");
    let src = "use local as web\nuse web::count as remote\nfn main() ! IO { println(web::count())\n println(remote()) }";
    write(&root, "app/src/main.tr", src);
    let out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .current_dir(root.join("app"))
        .args(["run", "--manifest", "trout.toml"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .collect::<Vec<_>>(),
        ["9", "5"]
    );
    write(
        &root,
        "app/src/main.tr",
        &src.replace("web::count as remote", "web::hidden as remote"),
    );
    let err = resolve_project(&root.join("app")).unwrap_err();
    assert!(
        err.message.contains("private") && err.message.contains("main.tr"),
        "{err}"
    );
    write(&root, "app/src/web.tr", "pub fn count() -> i64 { 3 }");
    let err = resolve_project(&root.join("app")).unwrap_err();
    assert!(err.message.contains("conflicts with a dependency"), "{err}");
}

#[test]
fn an_unsaved_workspace_import_discovers_the_new_dependency_module() {
    use std::collections::BTreeMap;
    use trout_check::manifest::resolve_project_with_sources;
    let root = NativeScratch::create().unwrap();
    write(
        &root,
        "app/trout.toml",
        &(manifest("app") + "[dependencies]\nwire={path=\"../wire\"}\n"),
    );
    write(&root, "wire/trout.toml", &manifest("wire"));
    write(&root, "wire/src/main.tr", "");
    write(&root, "wire/src/a.tr", "pub fn read() -> i64 { 1 }");
    write(&root, "wire/src/b.tr", "pub fn read() -> i64 { 2 }");
    let file = root.join("app/src/main.tr");
    let a = "use wire::a::read as value\nfn main() -> i64 { value() }";
    write(&root, "app/src/main.tr", a);
    let edited = a.replace("wire::a", "wire::b");
    let sources = BTreeMap::from([(file.canonicalize().unwrap(), edited.as_str())]);
    let project =
        resolve_project_with_sources(&root.join("app"), &Default::default(), &sources).unwrap();
    assert_eq!(
        project.resolutions.imports()[&file.canonicalize().unwrap()]["value"][0].module,
        "wire::b"
    );
    assert!(!project.files.iter().any(|(p, _, _)| p.ends_with("a.tr")));
    assert_eq!(fs::read_to_string(file).unwrap(), a);
}

#[test]
fn a_bad_qualifier_cannot_select_a_same_named_type() {
    let mut db = TroutDb::new();
    for use_site in [
        "fn f(p: jsno::Packet) {}",
        "fn f() { let p = jsno::Packet { n: 1 } }",
    ] {
        let error = db
            .set_file("main.tr", format!("struct Packet {{ n: i64 }}\n{use_site}"))
            .unwrap_err();
        assert!(error.contains("jsno::Packet"), "{error}");
    }
}

#[test]
fn loose_entry_discovers_transitive_siblings_and_explicit_seeds_once() {
    let root = NativeScratch::create().unwrap();
    write(
        &root,
        "main.tr",
        "use left\nuse right\nfn main() ! IO { println(left::value() + right::value()) }",
    );
    write(
        &root,
        "left.tr",
        "use shared::leaf as l\npub fn value() -> i64 { l::answer() }\n@test\nfn sibling_test() { assert_eq(value(), 21) }",
    );
    write(
        &root,
        "right/mod.tr",
        "use shared::leaf::answer as get\npub fn value() -> i64 { get() }",
    );
    write(
        &root,
        "shared/leaf.tr",
        "pub fn answer() -> i64 { 21 }\n@test\nfn sibling_test() { assert_eq(answer(), 21) }",
    );
    write(
        &root,
        "extra.tr",
        "use other\nfn extra() -> i64 { other::number() }",
    );
    write(&root, "other.tr", "pub fn number() -> i64 { 1 }");
    write(&root, "unrelated.tr", "invalid source");
    let invoke = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .current_dir(&*root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    assert_eq!(invoke(&["check", "--json", "main.tr"]).trim(), "[]");
    assert_eq!(invoke(&["run", "main.tr"]).trim(), "42");
    let tests = invoke(&["test", "--json", "main.tr"]);
    assert!(tests.contains("\"passed\": 2"), "{tests}");
    assert!(tests.contains("__left__sibling_test"), "{tests}");
    assert!(tests.contains("__shared__leaf__sibling_test"), "{tests}");
    let additional =
        ["shared/leaf.tr", "./left.tr", "extra.tr"].map(|p| root.join(p).display().to_string());
    let graph =
        trout_check::manifest::discover_loose_files(&root.join("main.tr"), &additional).unwrap();
    assert_eq!((graph.units.len(), graph.source_reads), (6, 6));
}

#[test]
fn loose_inputs_load_paired_specs_from_either_spelling() {
    let root = NativeScratch::create().unwrap();
    write(&root, "main.tr", "fn main() -> i64 { 42 }");
    write(
        &root,
        "main.spec.tr",
        "pub ghost fn valid(x: i64) -> bool { x > 0 }",
    );
    write(&root, "marker.tr", "fn marker() -> i64 { 42 }");
    for entry in ["main.spec.tr", "main.tr", "marker.tr"] {
        let additional = if entry == "marker.tr" {
            "main.spec.tr"
        } else {
            "marker.tr"
        };
        let db = TroutDb::from_loose_files(
            &root.join(entry),
            &[root.join(additional).display().to_string()],
        )
        .unwrap();
        assert_eq!(db.parsed_entries().len(), 3);
        assert!(db.declaration_index().is_ok());
    }
}

#[test]
fn loose_check_reports_missing_imports_and_cycles_at_the_importing_file() {
    let root = NativeScratch::create().unwrap();
    write(&root, "main.tr", "use view\nfn f() {}");
    for (source, expected) in [
        (
            "use nonexist\nfn f() {}",
            "unresolved module or item import nonexist",
        ),
        ("use missing::nested\nfn f() {}", "missing::nested"),
        ("use main\nfn f() {}", "cyclic module import"),
    ] {
        write(&root, "view.tr", source);
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .current_dir(&*root)
            .args(["check", "main.tr"])
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && err.contains(expected) && err.contains("view.tr:"),
            "{err}"
        );
    }
}

#[cfg(unix)]
#[test]
fn loose_imports_and_explicit_seeds_stay_inside_the_entry_directory() {
    let root = NativeScratch::create().unwrap();
    write(&root, "outside.tr", "pub fn value() -> i64 { 1 }");
    write(&root, "src/main.tr", "use view");
    std::os::unix::fs::symlink(root.join("outside.tr"), root.join("src/view.tr")).unwrap();
    let load = |args: &[String]| {
        trout_check::manifest::discover_loose_files(&root.join("src/main.tr"), args)
            .err()
            .expect("a source outside the entry directory must be refused")
    };
    assert!(load(&[]).message.contains("view.tr"));
    write(&root, "src/main.tr", "fn main() {}");
    assert!(
        load(&[root.join("outside.tr").display().to_string()])
            .message
            .contains("outside.tr")
    );
}

#[test]
fn qualified_specs_with_the_same_leaf_dispatch_in_both_orders() {
    let root = NativeScratch::create().unwrap();
    let left = "spec left.Reader { fn first(self) -> i64 }
struct A { n: i64 }
impl left.Reader for A { fn first(self) -> i64 { self.n } }
fn call_first(a: dyn left.Reader) -> i64 { a.first() }";
    let right = "spec right.Reader { fn second(self) -> i64 }
struct B { n: i64 }
impl right.Reader for B { fn second(self) -> i64 { self.n } }
fn call_second(b: dyn right.Reader) -> i64 { b.second() }";
    let main =
        "fn main() ! IO { println(call_first(A { n: 7 }))\n println(call_second(B { n: 11 })) }";
    for parts in [[left, right, main], [right, left, main]] {
        write(&root, "main.tr", &parts.join("\n"));
        let output = Command::new(env!("CARGO_BIN_EXE_trout"))
            .current_dir(&*root)
            .args(["run", "main.tr"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8(output.stdout)
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            ["7", "11"]
        );
        let wrong_bound = "fn needs_left[T: left.Reader](v: T) -> i64 { v.first() }
fn main() ! IO { println(needs_left(B { n: 11 })) }";
        write(
            &root,
            "main.tr",
            &[parts[0], parts[1], wrong_bound].join("\n"),
        );
        let output = Command::new(env!("CARGO_BIN_EXE_trout"))
            .current_dir(&*root)
            .args(["check", "main.tr"])
            .output()
            .unwrap();
        let diagnostic = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && diagnostic.contains("does not implement `left.Reader`"),
            "{diagnostic}"
        );
    }
}

#[test]
fn spec_owned_records_keep_their_layout_and_methods_in_both_orders() {
    let root = NativeScratch::create().unwrap();
    let left = "spec a { struct S { n: i64 }
    fn S() -> i64
}
impl a { fn S() -> i64 { 3 } }
impl a::S {
    fn new() -> a::S { a::S { n: 7 } }
    fn read(self) -> i64 { self.n }
}";
    let right = "spec b { struct S { flag: bool, value: i64 } }
impl b::S {
    fn new() -> b::S { b::S { flag: true, value: 11 } }
    fn read(self) -> i64 { self.value }
}";
    let run = |src: String| {
        write(&root, "main.tr", &src);
        let output = Command::new(env!("CARGO_BIN_EXE_trout"))
            .current_dir(&*root)
            .args(["run", "main.tr"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let main = "fn main() ! IO { println(a::S::new().read())\n println(b::S::new().read()) }";
    for parts in [[left, right, main], [right, left, main]] {
        assert_eq!(
            run(parts.join("\n")).lines().collect::<Vec<_>>(),
            ["7", "11"]
        );
    }
    let explicit = "fn read_s(s: a::S) -> i64 { s.read() }\nfn main() ! IO { println(read_s(a::S::new()) + a::S()) }";
    assert_eq!(run(format!("{left}\n{explicit}")).trim(), "10");
    write(
        &root,
        "main.tr",
        &format!("{left}\nfn read_s(s: S) -> i64 {{ s.read() }}"),
    );
    let error = TroutDb::from_loose_files(&root.join("main.tr"), &[])
        .err()
        .unwrap();
    assert!(
        error.contains("qualify it with its declaring spec"),
        "{error}"
    );
}

#[test]
fn specialization_does_not_capture_a_function_named_like_its_old_linkage() {
    let root = NativeScratch::create().unwrap();
    write(
        &root,
        "main.tr",
        "fn echo[T](v: T) -> T { v }
fn echo__i64(v: i64) -> i64 { v + 100 }
fn main() ! IO { println(echo[i64](7))
 println(echo__i64(7)) }",
    );
    for backend in ["cranelift", "llvm"] {
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .current_dir(&*root)
            .env("TROUT_CACHE_DIR", root.join("cache"))
            .args(["run", "--backend", backend, "main.tr"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8(out.stdout)
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            ["7", "107"]
        );
    }
}

#[test]
fn module_entry_and_retargeted_calls_keep_their_owners_in_mir_and_cached_objects() {
    let root = NativeScratch::create().unwrap();
    for (name, n) in [("left", 7), ("right", 11)] {
        write(
            &root,
            &format!("{name}.tr"),
            &format!("pub fn main() -> i64 {{ {n} }}"),
        );
    }
    for (name, expected, hit) in [("left", 7, false), ("left", 7, true), ("right", 11, false)] {
        write(
            &root,
            "main.tr",
            &format!("use {name}::main as selected\nfn main() ! IO {{ println(selected()) }}"),
        );
        let db = TroutDb::from_loose_files(&root.join("main.tr"), &[]).unwrap();
        let defs = db.codegen_bindings().unwrap();
        let selected = defs["main"]
            .reads
            .iter()
            .find(|r| r.name.name == "main")
            .unwrap();
        let mut mir = trout_mir::lower_to_mir("entry", &db.files(), &Default::default()).unwrap();
        let selected = selected.clone();
        mir.bind_origins(defs);
        let entry = mir
            .functions
            .iter()
            .find(|f| f.export_name == "trout_main")
            .unwrap();
        let target = entry
            .blocks
            .iter()
            .flat_map(|b| &b.stmts)
            .find_map(|stmt| {
                if let trout_mir::MirStmt::Call { callee, .. } = stmt {
                    Some(callee)
                } else {
                    None
                }
            })
            .expect("entry calls selected sibling");
        assert_eq!(mir.origins[target].id, selected);
        assert_eq!(
            trout_mir::interp::run_mir_main(&mir, 1000).unwrap().stdout,
            [expected.to_string()]
        );
        let executable = format!("program{}", std::env::consts::EXE_SUFFIX);
        let build = Command::new(env!("CARGO_BIN_EXE_trout"))
            .current_dir(&*root)
            .args([
                "build",
                "--bin",
                "--json",
                "--cache-dir",
                "cache",
                "-o",
                &executable,
                "main.tr",
            ])
            .output()
            .unwrap();
        assert!(
            build.status.success(),
            "{}",
            String::from_utf8_lossy(&build.stderr)
        );
        assert!(
            String::from_utf8_lossy(&build.stdout)
                .contains(&format!("\"object_cache_hit\": {hit}"))
        );
        let run = Command::new(root.join(executable)).output().unwrap();
        assert!(run.status.success());
        assert_eq!(
            String::from_utf8(run.stdout).unwrap().trim(),
            expected.to_string()
        );
    }
    write(
        &root,
        "main.tr",
        "use left\nfn helper() -> i64 { left::main() }",
    );
    let run = Command::new(env!("CARGO_BIN_EXE_trout"))
        .current_dir(&*root)
        .args(["build", "--bin", "main.tr"])
        .output()
        .unwrap();
    assert!(!run.status.success());
    assert!(String::from_utf8_lossy(&run.stderr).contains("entry point"));
}

#[test]
fn fixed_c_names_and_contract_wrapper_conflicts_report_both_declarations() {
    let root = NativeScratch::create().unwrap();
    write(
        &root,
        "abi.tr",
        "trusted extern \"C\" { fn helper(n: i64) -> i64 ! FFI }",
    );
    for name in ["helper", "trout_ffi_helper"] {
        write(
            &root,
            "main.tr",
            &format!("use abi\ntrusted extern \"C\" {{ fn {name}(x: i64) -> i64 ! FFI }}"),
        );
        let error = TroutDb::from_loose_files(&root.join("main.tr"), &[])
            .err()
            .unwrap();
        let message = error.to_string();
        assert!(
            message.contains("duplicate external symbol")
                && message.contains("main.tr:")
                && message.contains("abi.tr:"),
            "{message}"
        );
    }
}

#[test]
fn loading_a_sibling_does_not_introduce_its_enum_constructors() {
    let root = NativeScratch::create().unwrap();
    write(&root, "side.tr", "pub enum Color { Crimson, Green }");
    let entry = root.join("main.tr");
    write(&root, "main.tr", "use side\nfn main() { let c = Crimson }");
    let err = TroutDb::from_loose_files(&entry, &[]).expect_err("missing import");
    assert!(
        err.to_string().contains("unresolved value `Crimson`"),
        "{err}"
    );
    write(
        &root,
        "main.tr",
        "use side::Color\nfn main() { let c = Color::Crimson }",
    );
    let db = TroutDb::from_loose_files(&entry, &[]).unwrap();
    trout_mir::lower_to_mir("colors", &db.files(), &Default::default()).unwrap();
}

#[test]
fn public_facade_preserves_consumer_types_symbols_and_proof_dependencies_after_move() {
    let root = NativeScratch::create().unwrap();
    write(
        &root,
        "trout.toml",
        "[workspace]\nmembers=[\"app\",\"web\",\"engine\"]\n",
    );
    write(&root, "engine/trout.toml", &manifest("engine"));
    write(
        &root,
        "web/trout.toml",
        &(manifest("web") + "[dependencies]\ninner={package=\"engine\",path=\"../engine\"}\n"),
    );
    write(
        &root,
        "app/trout.toml",
        &(manifest("app") + "[dependencies]\nweb={path=\"../web\"}\n"),
    );
    write(&root, "engine/src/main.tr", "");
    write(
        &root,
        "engine/src/routing/mod.tr",
        "pub struct Router { pub n: i64 }\n",
    );
    write(
        &root,
        "engine/src/routing/nested.tr",
        "pub fn offset() -> i64 { 3 }\n",
    );
    write(
        &root,
        "web/src/main.tr",
        "pub use api::Router\npub use api::Router as Reply\npub use api::score\npub use api::score as grade\npub use api::engine as route\n",
    );
    write(
        &root,
        "app/src/main.tr",
        "use web::Router\nuse web::Reply\nuse web::score as s\nuse web::route::nested::offset\nuse web as w\nfn inspect(r: Reply) -> i64 { s(r) + w::grade(r) + offset() }\nfn main() ! IO { println(inspect(Router { n: 20 })) }\n",
    );
    let web = root.join("web");
    let app = root.join("app");
    let mut bindings = Vec::new();
    for (filename, expected) in [("first", "43"), ("moved", "45")] {
        write(
            &web,
            &format!("src/{filename}.tr"),
            &format!(
                "use inner::routing::Router\npub fn score(r: Router) -> i64 {{ r.n + {} }}\n",
                if filename == "first" { 0 } else { 1 }
            ),
        );
        write(
            &web,
            "src/api.tr",
            &format!(
                "pub use inner::routing as engine\npub use inner::routing::Router\npub use {filename}::score\n"
            ),
        );
        let mut db = TroutDb::new();
        let project = resolve_project(&app).unwrap();
        let ctx = IndexContext::project(&project).unwrap();
        db.set_resolved_project(project);
        let exports = db.resolutions().exports();
        let score = &exports["web::score"].target;
        assert_eq!(
            score.declaration_id(&ctx),
            exports["web::grade"].target.declaration_id(&ctx)
        );
        assert!(score.definition.ends_with(format!("{filename}.tr")));
        assert_eq!(
            exports["web::Router"].target.declaration_id(&ctx),
            exports["web::Reply"].target.declaration_id(&ctx)
        );
        let surface = db.check(Default::default()).surface;
        assert!(
            surface.iter().any(|s| s.qualified_name == "web::grade"
                && s.signature_summary.contains("fn web::grade(")),
            "{surface:?}"
        );
        bindings.push(db.proof_bindings()["inspect"].clone());
        let output = Command::new(env!("CARGO_BIN_EXE_trout"))
            .current_dir(&app)
            .env("TROUT_CACHE_DIR", root.join("cache"))
            .args(["run", "--manifest", "trout.toml"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), expected);
        fs::remove_file(web.join(format!("src/{filename}.tr"))).unwrap();
    }
    assert_ne!(bindings[0], bindings[1]);
}

#[test]
fn invalid_public_exports_identify_the_binding_and_cause() {
    let root = NativeScratch::create().unwrap();
    write(&root, "trout.toml", &manifest("lib"));
    write(
        &root,
        "src/owner.tr",
        "fn hidden() {}\npub(package) fn internal() {}\npub fn visible() {}\n",
    );
    for (src, fragments) in [
        (
            "pub use owner::hidden as leak",
            vec!["hidden", "owner.tr:", "main.tr:"],
        ),
        (
            "pub use owner::internal as leak",
            vec!["internal", "owner.tr:", "main.tr:"],
        ),
        (
            "pub use owner::visible as alias\npub use owner::visible as alias",
            vec!["competing", "alias", "main.tr:"],
        ),
        (
            "pub use owner::visible as alias\npub fn alias() {}",
            vec!["competing", "alias", "main.tr:"],
        ),
        (
            "pub use b as a\npub use a as b",
            vec!["cyclic public export", "lib::a", "lib::b", "main.tr:"],
        ),
    ] {
        write(&root, "src/main.tr", src);
        let error = resolve_project(&root)
            .expect_err("expected invalid facade")
            .message;
        for part in fragments {
            assert!(error.contains(part), "{src}: {error}");
        }
    }
}

#[test]
fn a_public_module_alias_discovers_standard_descendants() {
    let root = NativeScratch::create().unwrap();
    write(&root, "api.tr", "pub use std::bytes as buffer\n");
    write(
        &root,
        "main.tr",
        "use api::buffer::codec::signed16 as signed\nfn main() -> i16 { signed(1) }\n",
    );
    let db = TroutDb::from_loose_files(&root.join("main.tr"), &[]).unwrap();
    let exports = db.resolutions().exports();
    assert_eq!(exports["<loose>::api::buffer"].target.module, "std::bytes");
    let imports = db.resolved_imports();
    let binding = &imports[&root.join("main.tr").canonicalize().unwrap()]["signed"][0];
    assert_eq!(binding.module, "std::bytes::codec");
}

#[test]
fn reexported_dependency_requires_original_effect_and_trust_grants() {
    let root = NativeScratch::create().unwrap();
    write(
        &root,
        "app/trout.toml",
        &(manifest("app") + "[dependencies]\nweb={path=\"../web\"}\n"),
    );
    write(
        &root,
        "web/trout.toml",
        &(manifest("web") + "[dependencies]\nengine={path=\"../engine\"}\n"),
    );
    write(&root, "engine/trout.toml", &manifest("engine"));
    write(
        &root,
        "engine/src/main.tr",
        "@unverified\npub fn fast() -> i64 ! Net { 1 }\n",
    );
    for (facade, consumer) in [
        ("pub use engine::fast as call", "use web::call"),
        ("pub use engine::{fast as call}", "use web::{call}"),
    ] {
        write(&root, "web/src/main.tr", facade);
        write(
            &root,
            "app/src/main.tr",
            &format!("{consumer}\nfn main() -> i64 ! Net {{ call() }}\n"),
        );
        let mut db = TroutDb::new();
        db.set_resolved_project(resolve_project(&root.join("app")).unwrap());
        let checked = db.check(Default::default());
        for code in ["E0317", "L0102"] {
            assert!(
                checked
                    .diagnostics
                    .iter()
                    .any(|d| d.code == code && d.message.contains("engine")),
                "{facade}: {:?}",
                checked.diagnostics
            );
        }
    }
}

#[test]
fn changing_a_facade_rechecks_the_callers_obligation_on_warm_verify() {
    let root = NativeScratch::create().unwrap();
    write(
        &root,
        "main.tr",
        "use api::get\nfn caller() -> i64 ens ret == 0 { get(0) }\n",
    );
    write(
        &root,
        "owner.tr",
        "pub fn zero(x: i64) -> i64 req x == 0 ens ret == x { x }\npub fn one(x: i64) -> i64 req x == 1 ens ret == x { x }\n",
    );
    for (target, success) in [("zero", true), ("zero", true), ("one", false)] {
        write(
            &root,
            "api.tr",
            &format!("pub use owner::{target} as get\n"),
        );
        let output = Command::new(env!("CARGO_BIN_EXE_trout"))
            .current_dir(&*root)
            .args([
                "verify",
                "--strict",
                "--json",
                "--cache-dir",
                "cache",
                "main.tr",
            ])
            .output()
            .unwrap();
        let report = String::from_utf8(output.stdout).unwrap();
        assert_eq!(
            output.status.success(),
            success,
            "{report} {}",
            String::from_utf8_lossy(&output.stderr)
        );
        if !success {
            assert!(
                report.contains("refuted") && report.contains("caller"),
                "{report}"
            );
        }
    }
}

#[test]
fn standard_facades_load_only_the_requested_descendant_and_report_cycles() {
    let root = NativeScratch::create().unwrap();
    write(
        &root,
        "main.tr",
        "use std::api::route::child::score as score\nfn main() -> i64 { score() }\n",
    );
    write(&root, "stdlib/api.tr", "pub use std::real as route\n");
    write(&root, "stdlib/real.tr", "");
    write(
        &root,
        "stdlib/real/child.tr",
        "pub fn score() -> i64 { 2 }\n",
    );
    write(&root, "stdlib/real/broken.tr", "{");
    let check = || {
        Command::new(env!("CARGO_BIN_EXE_trout"))
            .current_dir(&*root)
            .env("TROUT_STD_PATH", root.join("stdlib"))
            .args(["check", "main.tr"])
            .output()
            .unwrap()
    };
    let good = check();
    assert!(
        good.status.success(),
        "{}",
        String::from_utf8_lossy(&good.stderr)
    );
    write(
        &root,
        "stdlib/api.tr",
        "pub use std::api::route::next as route\n",
    );
    let bad = check();
    assert!(!bad.status.success());
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("cyclic public export"),
        "{}",
        String::from_utf8_lossy(&bad.stderr)
    );
}

#[test]
fn moving_the_exported_type_changes_only_the_library_facade() {
    let root = NativeScratch::create().unwrap();
    let app = root.join("app");
    let web = root.join("web");
    write(
        &app,
        "trout.toml",
        &(manifest("app") + "[dependencies]\nweb={path=\"../web\"}\n"),
    );
    write(&web, "trout.toml", &manifest("web"));
    write(
        &app,
        "src/main.tr",
        "use web::Router\nuse web::provider as p\nfn take(x: Router) -> i64 { p::size(x) }\nfn main() -> i64 { take(p::make()) }\n",
    );
    write(
        &web,
        "src/router.tr",
        "pub struct Router { pub n: i64 }\npub fn make() -> Router { Router { n: 42 } }\npub fn size(x: Router) -> i64 { x.n }\n",
    );
    for owner in ["router", "routing"] {
        if owner == "routing" {
            fs::rename(web.join("src/router.tr"), web.join("src/routing.tr")).unwrap();
        }
        write(
            &web,
            "src/main.tr",
            &format!("pub use {owner}::Router\npub use {owner} as provider\n"),
        );
        let project = resolve_project(&app).unwrap();
        let context = IndexContext::project(&project).unwrap();
        let mut db = TroutDb::new();
        db.set_resolved_project(project);
        let consumer = app.join("src/main.tr").canonicalize().unwrap();
        let binding = &db.resolved_imports()[&consumer]["Router"][0];
        let id = binding.declaration_id(&context).unwrap();
        assert_eq!(id.name.module.segments, [owner]);
        assert_eq!(id.name.module.package.name, "web");
        assert!(binding.definition.ends_with(format!("{owner}.tr")));
        assert!(db.check(Default::default()).diagnostics.is_empty());
    }
}

#[test]
fn only_exact_file_and_directory_spellings_bind_a_facade() {
    let root = NativeScratch::create().unwrap();
    write(&root, "trout.toml", &manifest("lib"));
    write(
        &root,
        "src/api/router.tr",
        "pub struct Router { pub n: i64 }",
    );
    for import in ["Api::router", "api::Router", "api::router"] {
        write(&root, "src/main.tr", &format!("pub use {import}::Router"));
        let result = resolve_project(&root);
        if import == "api::router" {
            assert!(result.is_ok(), "{result:?}");
        } else {
            let err = result.expect_err("Trout import paths are case-sensitive");
            assert!(err.message.contains(import), "{err}");
        }
    }
}

#[test]
fn grouped_dependencies_and_public_module_aliases_select_the_same_declarations() {
    let root = NativeScratch::create().unwrap();
    write(
        &root,
        "app/trout.toml",
        &(manifest("app") + "[dependencies]\nweb={path=\"../web\"}\n"),
    );
    write(&root, "web/trout.toml", &manifest("web"));
    write(
        &root,
        "web/src/owner.tr",
        "pub struct Router { pub n: i64 }\npub fn score(r: Router) -> i64 { r.n }",
    );
    write(&root, "web/src/api.tr", "pub use owner as routing");
    let mut results = Vec::new();
    for (public, consumer) in [
        (
            "pub use api::routing::Router\npub use api::routing::score as get",
            "use web::Router as R\nuse web::get",
        ),
        (
            "pub use api::routing::{Router, score as get,}",
            "use web::{Router as R, get}",
        ),
    ] {
        write(&root, "web/src/main.tr", public);
        write(
            &root,
            "app/src/main.tr",
            &format!("{consumer}\nfn main() -> i64 {{ get(R {{ n: 42 }}) }}"),
        );
        let project = resolve_project(&root.join("app")).unwrap();
        let ctx = IndexContext::project(&project).unwrap();
        let files: Vec<_> = project.files.iter().map(|(p, _, _)| p.clone()).collect();
        let mut db = TroutDb::new();
        db.set_resolved_project(project);
        let imports = db.resolved_imports();
        let local = &imports[&root.join("app/src/main.tr").canonicalize().unwrap()];
        let ids: Vec<_> = ["R", "get"]
            .iter()
            .map(|name| local[*name][0].declaration_id(&ctx).unwrap())
            .collect();
        assert!(db.check(Default::default()).diagnostics.is_empty());
        results.push((ids, files));
    }
    assert_eq!(results[0], results[1]);
}

#[test]
fn invalid_group_members_report_their_source_range() {
    let root = NativeScratch::create().unwrap();
    write(&root, "trout.toml", &manifest("lib"));
    write(
        &root,
        "src/owner.tr",
        "pub fn a() {}\npub fn b() {}\npub(package) fn restricted() {}",
    );
    for (source, member) in [
        ("use owner::{a, missing}", "missing"),
        ("use std::{zMissing, aMissing}", "zMissing"),
        (
            "pub use owner::{restricted as z, restricted as a}",
            "restricted as z",
        ),
        ("use owner::{a, b as a}", "b as a"),
        ("spec S { use owner::{b as a} fn a() }", "b as a"),
        ("impl S { use owner::{b as a} fn a() {} }", "b as a"),
        ("use owner::a\nuse owner::{b as a}", "b as a"),
        ("pub use owner::{a, b as a}", "b as a"),
        (
            "pub use owner::{a, restricted as leak}",
            "restricted as leak",
        ),
    ] {
        write(&root, "src/main.tr", source);
        let err = resolve_project(&root).unwrap_err().message;
        let start = source.rfind(member).unwrap();
        assert!(
            err.contains(&format!("main.tr:{start}..{}", start + member.len())),
            "{source}: {err}"
        );
    }
    // A parse error names the line and column instead.
    write(&root, "src/main.tr", "use owner::{a, b as }");
    let err = resolve_project(&root).unwrap_err().message;
    assert!(err.contains("main.tr:1:21"), "{err}");
}

#[test]
fn grouped_impl_imports_discover_siblings_and_remain_local() {
    let root = NativeScratch::create().unwrap();
    write(
        &root,
        "owner.tr",
        "pub fn a() -> i64 { 1 }\npub fn b() -> i64 { 2 }",
    );
    let src = "spec S { fn sum() -> i64 }\nimpl S { use owner::{a, b as second}\nfn sum() -> i64 { a() + second() } }";
    let main = root.join("main.tr");
    write(&root, "main.tr", src);
    let db = TroutDb::from_loose_files(&main, &[]).unwrap();
    assert!(db.check(Default::default()).diagnostics.is_empty());
    let imports = db.resolved_imports();
    assert!(
        imports
            .get(&main.canonicalize().unwrap())
            .is_none_or(|i| !i.contains_key("second"))
    );
    let uses: Vec<_> = db
        .resolutions()
        .references(&main.canonicalize().unwrap())
        .filter(|(span, _)| src.get(span.start..span.end) == Some("second"))
        .map(|(_, r)| r.declaration.name.as_str())
        .collect();
    assert_eq!(uses, ["b"]);
}
