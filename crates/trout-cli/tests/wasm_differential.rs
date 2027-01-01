//! Compare the same Trout programs across the MIR interpreter, native LLVM and Wasm.
mod wasm_support;

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};
use trout_check::TargetProfile;
use trout_core::JsonVal;
use trout_llvm::NativeScratch;
use trout_lsp::json_rpc::{json_obj_get, parse_json};
use trout_mir::{interp::run_mir_main, lower_to_mir};
use trout_syntax::parse_source;

const FREE: TargetProfile = TargetProfile::WASM32_UNKNOWN;
const WASI: TargetProfile = TargetProfile::WASM32_WASIP1;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn trout(command: &str, target: Option<TargetProfile>, cwd: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_trout"));
    cmd.current_dir(cwd).args([command, "--backend", "llvm"]);
    if let Some(target) = target {
        cmd.args(["--target", target.triple]);
    }
    cmd
}

fn success(cmd: &mut Command) -> Output {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{cmd:?}: {}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn compare_with_mir(path: &Path) {
    let src = fs::read_to_string(path).unwrap();
    let mir = lower_to_mir(
        "differential",
        &[parse_source(&src).unwrap()],
        &Default::default(),
    )
    .unwrap();
    if mir
        .extern_fns
        .iter()
        .any(|f| f.name.starts_with("trout_rt_"))
        && !wasm_support::runtime_available(FREE)
    {
        return;
    }
    let reference =
        run_mir_main(&mir, 2_000_000).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    for target in [None, Some(FREE)] {
        let out = success(trout("run", target, &root()).arg(path));
        assert_eq!(
            out.stdout,
            reference.stdout_bytes,
            "{} {target:?}",
            path.display()
        );
        assert_eq!(out.status.code(), Some((reference.ret_i64 & 255) as i32));
    }
}

#[test]
fn freestanding_samples_match_mir_and_native_llvm() {
    if !wasm_support::available(FREE) {
        return;
    }
    for source in [
        "examples/runnable/fizzbuzz.tr",
        "examples/runnable/generics_math.tr",
        "examples/runnable/inventory.tr",
        "examples/runnable/verified_contracts.tr",
        "crates/trout-cli/tests/fixtures/large_pool.tr",
        "examples/runnable/pool_image_invert.tr",
    ] {
        compare_with_mir(&root().join(source));
    }
    let scratch = NativeScratch::create().unwrap();
    let path = scratch.join("ieee.tr");
    fs::write(
        &path,
        r#"
        fn main() -> i64 ! IO {
            let xs: Slice[f64] = [1.0e16, 1.0, 1.0]
            println((xs[0] + xs[1]) / 2.0)
            println((xs[1] + xs[2]) / 2.0)
            println(core::from_bits(9221120237041090560))
            println(core::from_bits(9218868437227405312))
            println(core::from_bits(-4503599627370496))
            println(core::from_bits(i64::MIN))
            println(999999.5)
            println(123456.5)
            println(0.00001)
            0
        }
    "#,
    )
    .unwrap();
    compare_with_mir(&path);
}

#[test]
fn node_calls_stripped_exports_and_shares_the_moving_average_layout() {
    if !wasm_support::available(FREE) {
        return;
    }
    let scratch = NativeScratch::create().unwrap();
    let path = scratch.join("math.wasm");
    let add = scratch.join("add.tr");
    fs::write(&add, "pub fn add(x: i64, y: i64) -> i64 { x + y }\n").unwrap();
    for file in ["stats.spec.tr", "stats.tr"] {
        fs::copy(
            root().join("examples/moving_avg").join(file),
            scratch.join(file),
        )
        .unwrap();
    }
    success(
        trout("build", Some(FREE), &scratch)
            .args(["--bin", "-o"])
            .arg(&path)
            .args(["stats.spec.tr", "stats.tr", "add.tr"]),
    );
    success(
        Command::new("node")
            .arg("-e")
            .arg(
                r#"
        const assert = require('node:assert/strict');
        const fs = require('node:fs');
        const mod = new WebAssembly.Module(fs.readFileSync(process.argv[1]));
        assert.deepEqual(WebAssembly.Module.imports(mod), []);
        const e = new WebAssembly.Instance(mod).exports;
        assert.equal(e.pkg__7x3c6c6f6f73653e__add__add(1099511627776n, 1n), 1099511627777n);
        assert.equal(e.trout_add, undefined);
        const pool = e.memory.grow(1) * 65536;
        const result = pool + 24, xs = pool + 48, arena = pool + 80;
        const mem = new DataView(e.memory.buffer);
        mem.setUint32(pool, arena, true);
        mem.setBigInt64(pool + 8, 39n, true);
        [1e16, 1, 1].forEach((v, i) => mem.setFloat64(xs + 8*i, v, true));
        e.moving_avg(xs, 3n, 2n, pool, result);
        assert.equal(mem.getBigInt64(result, true), 1n);
        assert.equal(mem.getUint32(result + 8, true), arena);
        assert.equal(mem.getBigInt64(result + 16, true), 2n);
        assert.equal(mem.getBigInt64(pool + 16, true), 39n);
        assert.equal(mem.getFloat64(arena, true), 5e15);
        assert.equal(mem.getFloat64(arena + 8, true), 1);
        mem.setBigInt64(pool + 8, 38n, true);
        mem.setBigInt64(pool + 16, 0n, true);
        e.moving_avg(xs, 3n, 2n, pool, result);
        assert.equal(mem.getBigInt64(result, true), 0n);
        assert.equal(mem.getBigInt64(pool + 16, true), 0n);
    "#,
            )
            .arg(path),
    );
}

#[test]
fn wasi_programs_match_native_runtime_and_filesystem_behavior() {
    if !wasm_support::available(WASI) {
        return;
    }
    for (dir, args) in [
        (".", &["examples/runnable/methods_and_pools.tr"][..]),
        (".", &["examples/runnable/stdlib_dyn_and_tests.tr"]),
        (".", &["examples/runnable/async_effect_poly.tr"]),
        (".", &["--manifest", "examples/project_demo/trout.toml"]),
        ("examples/apps/tjson", &[]),
    ] {
        let dir = root().join(dir);
        let native = success(trout("run", None, &dir).args(args));
        let wasi = success(trout("run", Some(WASI), &dir).args(args));
        assert_eq!(wasi.stdout, native.stdout, "{} {args:?}", dir.display());
        assert_eq!(wasi.status.code(), native.status.code());
    }
}

#[test]
fn wasi_replays_native_seeded_tests_and_event_order() {
    if !wasm_support::available(WASI) {
        return;
    }
    let tests = |target| {
        let out = success(trout("test", target, &root()).args([
            "--seed",
            "77",
            "--trace",
            "--json",
            "examples/runnable/async_effect_poly.tr",
        ]));
        let report = parse_json(std::str::from_utf8(&out.stdout).unwrap()).unwrap();
        let Some(JsonVal::Array(tests)) = json_obj_get(&report, "tests") else {
            panic!("missing tests")
        };
        let mut results = Vec::new();
        for test in tests {
            let JsonVal::Object(mut fields) = test.clone() else {
                panic!("missing test result")
            };
            fields.remove("duration_us");
            assert_eq!(fields["status"], JsonVal::Str("pass".into()));
            results.push(JsonVal::Object(fields));
        }
        assert!(
            results
                .iter()
                .any(|t| json_obj_get(t, "kind") == Some(&JsonVal::Str("unit".into())))
        );
        assert!(results.iter().any(|t| matches!(json_obj_get(t, "trace"), Some(JsonVal::Array(events)) if !events.is_empty())));
        results
    };
    assert_eq!(tests(Some(WASI)), tests(None));
}
