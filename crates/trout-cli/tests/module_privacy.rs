//! Visibility across file, package, and workspace boundaries at the CLI.
use std::{fs, path::Path, process::Command};
use trout_llvm::NativeScratch;

fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn manifest(name: &str) -> String {
    format!("[package]\nname = \"{name}\"\nversion = \"1.0.0\"\nentry = \"src/main.tr\"\n")
}

fn invoke(root: &Path, args: &[&str], success: bool) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .current_dir(root)
        .env("TROUT_CACHE_DIR", root.join(".cache"))
        .args(args)
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.success(), success, "{args:?}: {text}");
    text
}

#[test]
fn visibility_matrix_and_warm_edits() {
    let dir = NativeScratch::create().unwrap();
    write(
        &dir,
        "trout.toml",
        "[workspace]\nmembers = [\"lib\", \"app\"]\n",
    );
    write(&dir, "lib/trout.toml", &manifest("library"));
    write(
        &dir,
        "app/trout.toml",
        &(manifest("app") + "\n[dependencies]\ndata = {path = \"../lib\"}\n"),
    );
    for (visibility, same_package, dependent) in [
        ("pub ", true, true),
        ("pub(package) ", true, false),
        ("", false, false),
    ] {
        let definition = format!(
            "{visibility}fn item() -> i64 {{ 7 }}\n@test\nfn local() {{ assert_eq(item(), 7) }}"
        );
        write(&dir, "lib/src/api.tr", &definition);
        write(&dir, "lib/src/main.tr", "use api\nfn main() {}");
        for (location, prefix, allowed) in [
            ("lib/src/main.tr", "api", same_package),
            ("lib/src/nested/child.tr", "api", same_package),
            ("app/src/main.tr", "data::api", dependent),
        ] {
            let nested = location.contains("nested");
            if nested {
                write(&dir, "lib/src/main.tr", "use nested::child\nfn main() {}");
            }
            for source in [
                format!("use {prefix} as origin\nfn read() -> i64 {{ origin::item() }}"),
                format!("use {prefix}::item as get\nfn read() -> i64 {{ get() }}"),
                format!("use {prefix}\nfn read() -> i64 {{ {prefix}::item() }}"),
            ] {
                write(&dir, location, &source);
                let path = if location.starts_with("lib") {
                    "lib/trout.toml"
                } else {
                    "app/trout.toml"
                };
                let msg = invoke(&dir, &["check", "--manifest", path], allowed);
                if !allowed {
                    assert!(
                        msg.contains("api.tr:")
                            && msg.contains(location.rsplit('/').next().unwrap()),
                        "{msg}"
                    );
                }
            }
            write(&dir, location, "fn read() -> i64 { 0 }");
        }
    }
    write(&dir, "lib/src/main.tr", "use api\nfn main() {}");
    assert!(
        invoke(
            &dir,
            &["test", "--json", "--manifest", "lib/trout.toml"],
            true
        )
        .contains("\"passed\": 1")
    );
    // A path dependency outside the consumer workspace has the same package boundary.
    write(&dir, "trout.toml", "[workspace]\nmembers = [\"app\"]\n");
    write(
        &dir,
        "lib/src/api.tr",
        "pub(package) fn item() -> i64 { 7 }",
    );
    write(
        &dir,
        "app/src/main.tr",
        "use data::api::item as get\nfn main() -> i64 {get()}",
    );
    let msg = invoke(&dir, &["check", "--manifest", "app/trout.toml"], false);
    assert!(msg.contains("api.tr:") && msg.contains("main.tr:"), "{msg}");
}

#[test]
fn member_access_and_api_exposures() {
    let dir = NativeScratch::create().unwrap();
    let def = "pub struct R { x: i64, pub(package) y: i64 }\nimpl R { fn hidden(self) -> i64 { self.x } fn make() -> R { R { x: 1, y: 2 } } }\npub fn new() -> R { R::make() }";
    write(&dir, "api.tr", def);
    for body in [
        "api::R::make()",
        "api::R { x: 1, y: 2 }",
        "api::new().x",
        "api::new().hidden()",
    ] {
        write(
            &dir,
            "main.tr",
            &format!("use api\nfn main() {{ let x = {body} }}"),
        );
        let msg = invoke(&dir, &["check", "main.tr"], false);
        assert!(
            msg.contains("api.tr:") && msg.contains("main.tr:"),
            "{body}: {msg}"
        );
    }
    for decl in [
        "pub fn leak(x: Secret) {}",
        "pub type Alias = Secret",
        "pub struct R { pub field: Secret }",
        "pub fn leak(x: i64) -> i64 ens ok(ret) { x }",
    ] {
        write(
            &dir,
            "main.tr",
            &format!("struct Secret {{ n: i64 }}\nghost fn ok(v: i64) -> bool {{v == 1}}\n{decl}"),
        );
        assert!(invoke(&dir, &["check", "main.tr"], false).contains("exposes inaccessible"));
    }
    write(
        &dir,
        "main.tr",
        "pub fn outside() {}\npub(package) fn inside() {}\nfn local() {}",
    );
    let surface = invoke(&dir, &["query", "surface", "--json", "main.tr"], true);
    assert!(
        surface.contains("outside") && !surface.contains("inside") && !surface.contains("local"),
        "{surface}"
    );
}

#[test]
fn package_visibility_round_trips_and_rejects_unknown_scope() {
    use trout_syntax::{format_file, parse_source};
    let source = "pub(package) struct R { pub(package) x: i64 }\nimpl R { pub(package) fn f(self) -> i64 { self.x } }\npub(package) spec S { pub(package) fn g() -> i64 }\ntrusted extern \"C\" { pub(package) fn ext() -> i64 ! FFI }";
    let formatted = format_file(&parse_source(source).unwrap());
    assert_eq!(formatted.matches("pub(package)").count(), 6);
    assert_eq!(format_file(&parse_source(&formatted).unwrap()), formatted);
    assert!(parse_source("pub(workspace) fn bad() {}").is_err());
}

#[test]
fn typed_contracts_ghosts_and_aliases_observe_member_visibility() {
    let dir = NativeScratch::create().unwrap();
    write(
        &dir,
        "api.tr",
        "pub struct R { secret: i64 }\npub type Record = R\npub fn new() -> R { R { secret: 2 } }",
    );
    for decl in [
        "pub fn exposed() -> api::R ens ret.secret == 2 { api::new() }",
        "ghost fn read(r: api::R) -> i64 { r.secret }",
        "fn read(r: api::Record) -> i64 { r.secret }",
        "const X: i64 = api::new().secret",
        "pub spec S { pub fn read(r: api::R) -> i64 ens ret == r.secret }",
    ] {
        write(&dir, "main.tr", &format!("use api\n{decl}"));
        assert!(invoke(&dir, &["query", "surface", "--json", "main.tr"], false).contains("secret"));
    }
    for source in [
        "pub spec Api { struct Hidden { v: i64 } pub fn leak(x: Hidden) }",
        "pub spec Api { ghost fn ok(v: i64) -> bool {v == 1} pub fn leak() -> i64 ens ok(ret) }",
        "pub struct Record { secret: i64, inv self.secret >= 0 }",
    ] {
        write(&dir, "main.tr", source);
        assert!(invoke(&dir, &["check", "main.tr"], false).contains("inaccessible"));
    }
    write(
        &dir,
        "main.tr",
        "pub struct R { pub shown: i64, secret: i64 }\npub(package) fn internal() {}",
    );
    let doc = invoke(&dir, &["doc", "--no-verify", "main.tr"], true);
    assert!(doc.contains("shown") && !doc.contains("secret") && !doc.contains("internal"));
    let doc = invoke(
        &dir,
        &[
            "doc",
            "--no-verify",
            "--include-private",
            "main.tr",
        ],
        true,
    );
    assert!(doc.contains("secret") && doc.contains("internal"));
}

#[test]
fn changing_a_ghost_accessor_invalidates_its_consumers_proof() {
    let dir = NativeScratch::create().unwrap();
    write(&dir, "main.tr", "use api\nfn main() {}");
    let source = "pub struct R { x: i64, y: i64 }\npub ghost fn project(r: R) -> i64 { r.x }\npub fn read(r: R) -> i64 ens ret == project(r) { r.x }";
    write(&dir, "api.tr", source);
    let args = [
        "verify",
        "--strict",
        "--json",
        "--cache-dir",
        "proofs",
        "main.tr",
    ];
    invoke(&dir, &args, true);
    invoke(&dir, &args, true);
    write(&dir, "api.tr", &source.replacen("{ r.x }", "{ r.y }", 1));
    assert!(invoke(&dir, &args, false).contains("\"verified\": false"));
}
