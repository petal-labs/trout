use std::{fs, path::Path};
use trout_check::resolve_project;
use trout_db::TroutDb;

#[test]
fn original_names_survive_linking_and_project_replacement() {
    let root = std::env::temp_dir().join(format!("trout_index_{}", std::process::id()));
    fs::create_dir_all(root.join("lib")).unwrap();
    fs::write(
        root.join("lib/trout.toml"),
        "[package]\nname = \"wire\"\nversion = \"2.0.0\"\nentry = \"lib.tr\"\n",
    )
    .unwrap();
    fs::write(
        root.join("lib/lib.tr"),
        "pub struct Client {\n    value: i64,\n}\n\npub fn encode() -> i64 {\n    7\n}\n",
    )
    .unwrap();
    let mut db = TroutDb::new();
    let load = |db: &mut TroutDb, alias: &str| {
        fs::write(root.join("trout.toml"), format!("[package]\nname = \"app\"\nentry = \"main.tr\"\n[dependencies]\n{alias} = {{ package = \"wire\", path = \"lib\" }}\n")).unwrap();
        fs::write(
            root.join("main.tr"),
            format!("use {alias}\n\nspec Render {{\n    fn draw(self) -> i64\n}}\n\nimpl Render for {alias}::Client {{\n    fn draw(self) -> i64 {{\n        1\n    }}\n}}\n\nfn main() -> i64 {{\n    {alias}::encode()\n}}\n"),
        )
        .unwrap();
        let mut project = resolve_project(&root).unwrap();
        let src = "impl wire::Client {\n    fn std_member(self) {}\n}\n";
        let mut ast = trout_syntax::parse_source(src).unwrap();
        ast.std_module = Some("std::probe".into());
        project
            .files
            .push(("<std>/probe.tr".into(), src.into(), ast));
        db.set_resolved_project(project);
        let index = db.declaration_index().unwrap();
        let decl = index
            .declarations()
            .iter()
            .find(|d| d.id.name.name == "encode")
            .unwrap();
        assert_eq!(decl.id.name.module.package.name, "wire");
        assert_eq!(decl.id.name.module.package.locator, "lib");
        assert!(decl.id.name.module.segments.is_empty());
        let implementation = index
            .declarations()
            .iter()
            .find(|d| d.id.name.name == "draw" && d.definition.is_some())
            .unwrap();
        let std_member = index
            .declarations()
            .iter()
            .find(|d| d.id.name.name == "std_member")
            .unwrap();
        assert_eq!(std_member.id.name.module.package.source, "toolchain");
        (
            decl.id.encode(),
            implementation.id.encode(),
            std_member.id.encode(),
        )
    };
    assert_eq!(load(&mut db, "wire"), load(&mut db, "transport"));
    let mut project = resolve_project(&root).unwrap();
    project.packages.get_mut("wire").unwrap().source_label = format!(
        "git+{}#123",
        trout_check::paths::file_uri(&root.join("repo"))
    );
    db.set_resolved_project(project.clone());
    let pkg = db
        .declaration_index()
        .unwrap()
        .modules()
        .find(|(m, _)| m.package.name == "wire")
        .unwrap()
        .0
        .package
        .clone();
    assert_eq!(pkg.source, "git-file#123");
    assert_eq!(pkg.locator, "repo");
    project.packages.get_mut("wire").unwrap().source_label = "registry+test".into();
    db.set_resolved_project(project);
    assert_ne!(
        pkg,
        db.declaration_index()
            .unwrap()
            .modules()
            .find(|(m, _)| m.package.name == "wire")
            .unwrap()
            .0
            .package
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn failed_loose_edit_preserves_snapshot_and_successful_edit_replaces_it() {
    let mut db = TroutDb::new();
    db.set_files([
        ("root/main.tr".into(), "fn app() {\n}\n".into()),
        ("root/a.tr".into(), "fn f() {\n}\n".into()),
    ])
    .unwrap();
    let previous = db
        .declaration_index()
        .unwrap()
        .declarations()
        .iter()
        .find(|r| r.id.name.name == "app")
        .unwrap()
        .id
        .clone();
    assert!(previous.name.module.segments.is_empty());
    assert!(db.set_file("root/main.tr", "fn {").is_err());
    assert!(
        db.declaration_index()
            .unwrap()
            .find(&previous.name)
            .is_some()
    );
    db.set_file("root/main.tr", "fn changed() {\n}\n").unwrap();
    assert!(
        db.declaration_index()
            .unwrap()
            .find(&previous.name)
            .is_none()
    );
    let cache = db.declaration_index().unwrap();
    assert!(std::ptr::eq(cache, db.declaration_index().unwrap()));
    assert!(
        cache
            .modules()
            .any(|(m, files)| m.segments == ["a"] && files[0].as_ref() == Path::new("root/a.tr"))
    );
}

#[test]
fn proof_bindings_follow_the_selected_declaration_across_edits() {
    let mut db = TroutDb::new();
    let caller = |module: &str, alias: &str| {
        format!("use {module}::value as {alias}\nfn caller() -> i64 {{ {alias}() }}")
    };
    let body = "pub fn value() -> i64 { 7 }";
    db.set_files([
        ("main.tr".into(), caller("left", "read")),
        ("left.tr".into(), body.into()),
        ("right.tr".into(), body.into()),
    ])
    .unwrap();
    let original = db.proof_bindings();
    let graph_key = db.proof_graph_key("caller", "value()", &[]);
    assert_eq!(original.len(), 3);
    db.set_file("main.tr", caller("left", "longer_spelling"))
        .unwrap();
    assert_eq!(db.proof_bindings(), original);
    assert_eq!(db.proof_graph_key("caller", "value()", &[]), graph_key);
    db.set_file("main.tr", caller("right", "longer_spelling"))
        .unwrap();
    let rebound = db.proof_bindings();
    assert_ne!(rebound["caller"], original["caller"]);
    assert_ne!(db.proof_graph_key("caller", "value()", &[]), graph_key);
    for (symbol, key) in original {
        if symbol != "caller" {
            assert_eq!(rebound[&symbol], key);
        }
    }
}
