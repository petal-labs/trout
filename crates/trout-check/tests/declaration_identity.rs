use std::path::Path;
use trout_check::identity::{DeclarationId, DeclarationIndex, IndexContext, Kind, ModuleId, Space};
use trout_syntax::parse_source;

fn index(root: &str, sources: &[(&str, &str)]) -> DeclarationIndex {
    let entries: Vec<_> = sources
        .iter()
        .map(|(p, s)| (Path::new(root).join(p), parse_source(s).unwrap()))
        .collect();
    IndexContext::loose(&Path::new(root).join("main.tr"))
        .index_parsed(entries.iter().map(|(p, ast)| (p.as_path(), ast)))
        .unwrap()
}

fn keys(index: &DeclarationIndex) -> Vec<Vec<u8>> {
    let mut ids: Vec<_> = index
        .declarations()
        .iter()
        .map(|r| {
            let id = &r.id;
            let bytes = id.encode();
            assert_eq!(DeclarationId::decode(&bytes).as_ref(), Some(id));
            assert_eq!(index.get(index.find(&id.name).unwrap()).unwrap().id, *id);
            bytes
        })
        .collect();
    ids.sort();
    ids
}

#[test]
fn module_members_survive_relocation_aliases_and_file_order() {
    let src = "pub struct Client {\n    n: i64,\n}\n\nimpl Client {\n    pub fn new() -> i64 {\n        1\n    }\n}\n";
    let spec = "spec Counter {\n    fn count() -> i64\n}\n";
    let body = "impl Counter {\n    fn count() -> i64 {\n        1\n    }\n}\n";
    let implementation = "use response::json as wire\n\nspec Render {\n    fn draw(self) -> i64\n}\n\nimpl Render for wire::Client {\n    fn draw(self) -> i64 {\n        1\n    }\n}\n";
    let mut units = vec![
        ("main.tr", implementation),
        ("response/json.tr", src),
        ("response/html/mod.tr", src),
        ("counter.spec.tr", spec),
        ("counter.tr", body),
    ];
    let left = index("checkout_one", &units);
    assert!(left.conflicts().is_empty());
    let count = left
        .declarations()
        .iter()
        .find(|d| d.id.name.name == "count")
        .unwrap();
    assert!(
        count
            .signature
            .as_ref()
            .unwrap()
            .file
            .ends_with("counter.spec.tr")
    );
    assert!(
        count
            .definition
            .as_ref()
            .unwrap()
            .file
            .ends_with("counter.tr")
    );
    let constructors: Vec<_> = left
        .declarations()
        .iter()
        .filter(|d| d.id.name.name == "new")
        .collect();
    assert_eq!(constructors.len(), 2);
    assert_ne!(constructors[0].id, constructors[1].id);
    let methods: Vec<_> = left
        .declarations()
        .iter()
        .filter(|d| d.id.name.name == "draw")
        .collect();
    assert_ne!(methods[0].id.name.owner, methods[1].id.name.owner);
    let renamed = implementation.replace("wire", "codec");
    units[0].1 = &renamed;
    units.reverse();
    assert_eq!(keys(&left), keys(&index("other/checkout", &units)));
    let changed = renamed.replace("response::json", "response::html");
    units.last_mut().unwrap().1 = &changed;
    assert_ne!(keys(&left), keys(&index("other/checkout", &units)));
}

#[test]
fn covers_item_kinds_and_reports_both_duplicate_locations() {
    let source = "type Token = i64\n\nconst COUNT: i64 = 1\n\nghost fn witness() -> i64 {\n    1\n}\n\nenum Event {\n    Open,\n}\n\n@test\nfn smoke() {\n    assert(true)\n}\n";
    let corpus = index("kinds", &[("main.tr", source)]);
    for (name, kind) in [
        ("Token", Kind::Alias),
        ("COUNT", Kind::Constant),
        ("witness", Kind::Ghost),
        ("Event", Kind::Enum),
        ("Open", Kind::Variant),
        ("smoke", Kind::Function),
    ] {
        let d = corpus
            .declarations()
            .iter()
            .find(|d| d.id.name.name == name)
            .unwrap();
        assert_eq!(d.id.kind, kind);
        assert_eq!(d.is_test, name == "smoke");
        assert_eq!(d.id.name.space, kind.space());
    }
    let duplicate = index(
        "dups",
        &[
            ("a.tr", "struct S {\n    x: i64,\n}\n"),
            ("a.spec.tr", "type S = i64\n"),
        ],
    );
    let conflict = &duplicate.conflicts()[0];
    assert_eq!(conflict.name, "S");
    assert_ne!(conflict.first.file, conflict.second.file);
    assert!(conflict.first.span.end > 0 && conflict.second.span.end > 0);
    assert!(
        duplicate
            .find(&duplicate.declarations()[0].id.name)
            .is_none()
    );
    let separated = index(
        "spaces",
        &[(
            "main.tr",
            "type Name = i64\n\nfn Name() -> i64 {\n    0\n}\n",
        )],
    );
    assert!(separated.conflicts().is_empty());
    assert_eq!(separated.declarations()[1].id.name.space, Space::Value);
    let compete = index("owners", &[("a/mod.tr", ""), ("a.tr", "")]);
    assert_eq!(compete.conflicts().len(), 1);
}

#[test]
fn encoding_is_framed_versioned_and_strict() {
    let corpus = index("fixture", &[("main.tr", "fn f() {\n}\n")]);
    let id = &corpus.declarations()[0].id;
    let golden =
        b"trout-decl\x01\0\0\0\0\0\0\0\0\x05\0\0\0loose\0\0\0\0\0\0\0\0\0\0\0\0\0\x01\0\0\0f";
    assert_eq!(id.encode(), golden);
    let module = &*id.name.module;
    let module_bytes = module.encode();
    assert_eq!(ModuleId::decode(&module_bytes).as_ref(), Some(module));
    assert!(ModuleId::decode(golden).is_none());
    assert!(DeclarationId::decode(&module_bytes).is_none());
    assert!(ModuleId::decode(&module_bytes[..module_bytes.len() - 1]).is_none());
    for n in 0..golden.len() {
        assert!(DeclarationId::decode(&golden[..n]).is_none());
    }
    let mut bytes = id.encode();
    bytes.push(0);
    assert!(DeclarationId::decode(&bytes).is_none());
    bytes[10] = 2;
    assert!(DeclarationId::decode(&bytes).is_none());
    let mut other = id.clone();
    std::sync::Arc::make_mut(&mut other.name.module).segments = vec!["ab".into(), "c".into()];
    let left = other.encode();
    std::sync::Arc::make_mut(&mut other.name.module).segments = vec!["a".into(), "bc".into()];
    assert_ne!(left, other.encode());
}

#[test]
fn generic_impl_arguments_and_nested_members_remain_distinct() {
    let spec = "spec Render {\n    struct Item {\n        count: i64,\n    }\n    enum Event {\n        Ping,\n    }\n    type Code = i64\n    const FLAG: i64 = 1\n    ghost fn ok() -> bool {\n        true\n    }\n}\n";
    let implementations = "impl[T] Render for Packet[T] {\n    fn run(self) {}\n}\nimpl Render for Packet[i64] {\n    fn run(self) {}\n}\n";
    let a = index("x", &[("main.tr", spec), ("impls.tr", implementations)]);
    let renamed = implementations.replace("[T]", "[U]");
    assert_eq!(
        keys(&a),
        keys(&index("y", &[("main.tr", spec), ("impls.tr", &renamed)]))
    );
    assert_eq!(
        a.declarations()
            .iter()
            .filter(|d| d.id.name.name == "run")
            .count(),
        2
    );
    for member in ["Item", "Event", "Ping", "Code", "FLAG", "ok"] {
        assert!(
            !a.declarations()
                .iter()
                .find(|d| d.id.name.name == member)
                .unwrap()
                .id
                .name
                .owner
                .is_empty()
        );
    }
}

#[test]
fn generic_spec_signature_pairs_with_alpha_renamed_implementation() {
    let spec = "spec Mapper[T, !E] {\n    fn map(x: T) -> T ! E\n}\n";
    let body = "impl[U, !F] Mapper[U, !F] {\n    fn map(x: U) -> U ! F {\n        x\n    }\n}\n";
    let index = index("generic", &[("main.spec.tr", spec), ("main.tr", body)]);
    let members: Vec<_> = index
        .declarations()
        .iter()
        .filter(|d| d.id.name.name == "map")
        .collect();
    assert_eq!(members.len(), 1);
    assert!(members[0].signature.is_some() && members[0].definition.is_some());
}
