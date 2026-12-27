mod wasm_support;

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};
use trout_check::TargetProfile;
use trout_llvm::NativeScratch;
use trout_lsp::json_rpc::{json_bool, json_obj_get, parse_json};

const FREE: TargetProfile = TargetProfile::WASM32_UNKNOWN;
const WASI: TargetProfile = TargetProfile::WASM32_WASIP1;

fn trout(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_trout"));
    command.current_dir(dir).env("TROUT_HOME", dir.join("home"));
    for suffix in ["WASM32_WASIP1", "WASM32_UNKNOWN_UNKNOWN"] {
        for name in ["TROUT_SYSROOT", "TROUT_RUNTIME_ARCHIVE", "TROUT_LINKER"] {
            command.env_remove(format!("{name}_{suffix}"));
        }
    }
    command
}

fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn wasm_targets_select_llvm_and_cache_objects_separately() {
    let dir = NativeScratch::create().unwrap();
    fs::write(dir.join("main.tr"), "fn main() -> i64 { 0 }").unwrap();
    for target in [WASI, FREE] {
        let ir = success(
            trout(&dir)
                .args(["build", "--target", target.triple, "--emit-ir", "main.tr"])
                .output()
                .unwrap(),
        );
        assert!(
            ir.contains(&format!("target triple = \"{}\"", target.triple)),
            "{ir}"
        );
        // Backend rejection must precede source lookup and hold regardless of flag order.
        let out = trout(&dir)
            .args([
                "build",
                "--target",
                target.triple,
                "--backend",
                "cranelift",
                "--release",
                "missing.tr",
            ])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("use --backend llvm or omit --backend")
        );
    }
    fs::write(
        dir.join("lib.tr"),
        "fn add(a: i64, b: i64) -> i64 { a +% b }",
    )
    .unwrap();
    let out = trout(&dir)
        .args(["build", "--bin", "--target", WASI.triple, "lib.tr"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("requires a `fn main()`"));
    if !wasm_support::has_wasm_clang() {
        return;
    }
    for (target, hit) in [(WASI, false), (FREE, false), (WASI, true), (FREE, true)] {
        let report = success(
            trout(&dir)
                .args([
                    "build",
                    "--target",
                    target.triple,
                    "--cache-dir",
                    "cache",
                    "--json",
                    "-o",
                    "main.o",
                    "main.tr",
                ])
                .output()
                .unwrap(),
        );
        let parsed = parse_json(&report).unwrap();
        assert_eq!(
            json_bool(json_obj_get(&parsed, "object_cache_hit").unwrap()),
            Some(hit)
        );
        assert!(
            fs::read(dir.join("main.o"))
                .unwrap()
                .starts_with(b"\0asm\x01\0\0\0")
        );
    }
}

#[test]
fn freestanding_library_and_print_module_link_without_a_sysroot() {
    if !wasm_support::available(FREE) {
        return;
    }
    let dir = NativeScratch::create().unwrap();
    fs::write(
        dir.join("lib.tr"),
        "pub fn add(a: i64, b: i64) -> i64 { a +% b }",
    )
    .unwrap();
    success(
        trout(&dir)
            .args(["build", "--bin", "--target", FREE.triple, "lib.tr"])
            .output()
            .unwrap(),
    );
    let check = r#"
        const assert = require('node:assert/strict');
        const module_ = new WebAssembly.Module(require('node:fs').readFileSync('a.wasm'));
        assert.deepEqual(WebAssembly.Module.imports(module_), []);
        const {exports} = new WebAssembly.Instance(module_);
        assert.equal(exports.add(19n, 23n), 42n);
        assert.equal(exports.trout_add, undefined);
        assert.ok(exports.memory instanceof WebAssembly.Memory);
    "#;
    success(
        Command::new("node")
            .current_dir(&*dir)
            .args(["-e", check])
            .output()
            .unwrap(),
    );
    fs::write(dir.join("main.tr"), "fn main() ! IO { println(42) }").unwrap();
    success(
        trout(&dir)
            .args([
                "build",
                "--bin",
                "--lto=thin",
                "--target",
                FREE.triple,
                "-o",
                "print.wasm",
                "main.tr",
            ])
            .output()
            .unwrap(),
    );
    let check = r#"
        const assert = require('node:assert/strict');
        const m = new WebAssembly.Module(require('node:fs').readFileSync('print.wasm'));
        assert.deepEqual(WebAssembly.Module.imports(m), [{ module: 'trout', name: 'print_i64', kind: 'function' }]);
        new WebAssembly.Instance(m, {trout: {print_i64: n => console.log(n.toString())}}).exports.main();
    "#;
    assert_eq!(
        success(
            Command::new("node")
                .current_dir(&*dir)
                .args(["-e", check])
                .output()
                .unwrap()
        ),
        "42\n"
    );
}

#[test]
fn freestanding_exports_only_pub_functions_and_main() {
    if !wasm_support::available(FREE) {
        return;
    }
    let dir = NativeScratch::create().unwrap();
    fs::write(
        dir.join("main.tr"),
        "pub fn add(a: i64, b: i64) -> i64 { a +% b }\n\
         fn helper(a: i64) -> i64 { a *% 3 }\n\
         fn main() -> i64 { helper(add(1, 2)) }",
    )
    .unwrap();
    for release in [false, true] {
        let mut command = trout(&dir);
        command.args(["build", "--bin", "--target", FREE.triple]);
        if release {
            command.arg("--release");
        }
        success(
            command
                .args(["-o", "exports.wasm", "main.tr"])
                .output()
                .unwrap(),
        );
        let check = r#"
            const assert = require('node:assert/strict');
            const m = new WebAssembly.Module(require('node:fs').readFileSync('exports.wasm'));
            const names = WebAssembly.Module.exports(m).map(e => e.name).sort();
            assert.ok(names.includes('add'), names.join());
            assert.ok(names.includes('main'), names.join());
            assert.ok(!names.includes('helper') && !names.includes('trout_helper'), names.join());
        "#;
        success(
            Command::new("node")
                .current_dir(&*dir)
                .args(["-e", check])
                .output()
                .unwrap(),
        );
    }
}

#[test]
fn freestanding_release_closed_form_sum_links_multi3() {
    if !wasm_support::available(FREE) {
        return;
    }
    let dir = NativeScratch::create().unwrap();
    fs::write(
        dir.join("main.tr"),
        "pub fn sumsq(n: i64) -> i64 {\n\
         \x20   let mut acc: i64 = 0\n\
         \x20   for i in 0..n { acc = acc +% (i *% i) }\n\
         \x20   acc\n\
         }\n\
         fn main() -> i64 { 0 }",
    )
    .unwrap();
    success(
        trout(&dir)
            .args([
                "build",
                "--bin",
                "--release",
                "--target",
                FREE.triple,
                "-o",
                "sumsq.wasm",
                "main.tr",
            ])
            .output()
            .unwrap(),
    );
    // Sum of i*i for i in 0..n is (n-1)n(2n-1)/6, which fits i64 for n = 3_000_000.
    let check = r#"
        const assert = require('node:assert/strict');
        const m = new WebAssembly.Module(require('node:fs').readFileSync('sumsq.wasm'));
        const { sumsq } = new WebAssembly.Instance(m).exports;
        for (const n of [0n, 1n, 2n, 10n, 1000n, 65537n, 3000000n]) {
            const expected = n === 0n ? 0n : (n - 1n) * n * (2n * n - 1n) / 6n;
            assert.equal(sumsq(n), expected, `n=${n}`);
        }
    "#;
    success(
        Command::new("node")
            .current_dir(&*dir)
            .args(["-e", check])
            .output()
            .unwrap(),
    );
}

#[test]
fn freestanding_runtime_is_resolved_only_when_used() {
    let dir = NativeScratch::create().unwrap();
    fs::write(
        dir.join("runtime.tr"),
        "fn entry() -> f64 { core::sqrt(4.0) }",
    )
    .unwrap();
    let out = trout(&dir)
        .args(["build", "--bin", "--target", FREE.triple, "runtime.tr"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains("--runtime-archive"), "{error}");

    let archive = dir.join("libtrout_rt.a");
    fs::write(&archive, b"!<arch>\n").unwrap();
    success(
        trout(&dir)
            .args(["setup", "sysroot", FREE.triple, "--runtime-archive"])
            .arg(&archive)
            .output()
            .unwrap(),
    );
    let home = dir.join("home/sysroots").join(FREE.triple);
    assert!(home.join("lib/libtrout_rt.a").is_file());
    assert!(!home.join("sysroot").exists());
    // Reinstalling from the active bundle must copy the input before replacing it.
    success(
        trout(&dir)
            .args([
                "setup",
                "sysroot",
                FREE.triple,
                "--force",
                "--runtime-archive",
            ])
            .arg(home.join("lib/libtrout_rt.a"))
            .output()
            .unwrap(),
    );
    assert_eq!(
        fs::read(home.join("lib/libtrout_rt.a")).unwrap(),
        b"!<arch>\n"
    );

    let doctor = success(trout(&dir).args(["doctor", "--json"]).output().unwrap());
    let doctor = parse_json(&doctor).unwrap();
    let cross = json_obj_get(&doctor, "cross_linking").unwrap();
    assert!(
        json_obj_get(cross, "wasm_ld_available")
            .and_then(json_bool)
            .is_some()
    );
    assert!(json_obj_get(cross, "wasm_ld_path").is_some());
    assert!(json_obj_get(cross, "wasm_runners").is_some());
    let trout_core::JsonVal::Array(roots) = json_obj_get(cross, "sysroots").unwrap() else {
        panic!("expected sysroots array")
    };
    assert_eq!(roots.len(), 1);
    assert_eq!(
        json_obj_get(&roots[0], "has_runtime").and_then(json_bool),
        Some(true)
    );
    assert_eq!(
        json_obj_get(&roots[0], "has_sysroot").and_then(json_bool),
        Some(false)
    );
}
