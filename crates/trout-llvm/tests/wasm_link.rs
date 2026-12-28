use std::{fs, process::Command};
#[cfg(unix)]
use std::{
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};
use trout_check::TargetProfile;
use trout_llvm::{
    CrossLinkConfig, LinkInputs, LtoMode, NativeEntry, NativeScratch, clang_binary,
    compile_entry_object_for_target, discover_lld_for_target, link_native_for_target,
};

#[cfg(unix)]
fn fixture_linker(dir: &Path, name: &str) -> PathBuf {
    // A concurrently spawned child can inherit a write handle to a generated
    // executable. Link to an existing script so Linux never sees a busy writer.
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/wasm-linkers")
        .join(name);
    let linker = dir.join(name);
    symlink(fixture, &linker).unwrap();
    linker
}

#[cfg(unix)]
#[test]
fn freestanding_and_wasi_forward_their_own_link_inputs() {
    let dir = NativeScratch::create().unwrap();
    let linker = fixture_linker(&dir, "rust-lld");
    let sysroot = dir.join("sdk");
    let libdir = sysroot.join("lib/wasm32-wasi");
    fs::create_dir_all(&libdir).unwrap();
    for name in ["crt1-command.o", "libc.a"] {
        fs::write(libdir.join(name), []).unwrap();
    }
    for target in [TargetProfile::WASM32_UNKNOWN, TargetProfile::WASM32_WASIP1] {
        let config = CrossLinkConfig {
            linker: Some(linker.clone()),
            sysroot: target.is_wasi().then(|| sysroot.clone()),
        };
        let entry = if target.is_wasi() {
            NativeEntry::Object(b"entry")
        } else {
            NativeEntry::None
        };
        link_native_for_target(
            LinkInputs {
                entry,
                object: b"trout object",
                runtime: target.is_wasi().then_some((b"archive", "-lc")),
                runtime_archive: None,
                strip: false,
            },
            target,
            LtoMode::None,
            "-O3",
            &dir.join("out.wasm"),
            &dir,
            &config,
        )
        .unwrap();
        let args = fs::read_to_string(dir.join("rust-lld.args")).unwrap();
        assert!(args.starts_with("-flavor\nwasm\n"));
        for flag in ["--gc-sections", "--export-memory"] {
            assert!(args.lines().any(|arg| arg == flag), "{args}");
        }
        assert_eq!(args.contains("--no-entry"), target.is_freestanding_wasm());
        for arg in ["crt1-command.o", "entry.o", "libtrout_rt.a", "-lc"] {
            assert_eq!(args.contains(arg), target.is_wasi(), "{args}");
        }
        assert_eq!(args.contains(libdir.to_str().unwrap()), target.is_wasi());
    }
}

#[test]
fn real_freestanding_link_accepts_wasm_objects_and_thin_bitcode() {
    let target = TargetProfile::WASM32_UNKNOWN;
    let clang_support = Command::new(clang_binary())
        .arg("--print-targets")
        .output()
        .is_ok_and(|out| {
            out.status.success() && String::from_utf8_lossy(&out.stdout).contains("wasm32")
        });
    if !clang_support || discover_lld_for_target(target).is_none() {
        assert!(
            std::env::var_os("TROUT_REQUIRE_WASM_TESTS").is_none(),
            "real Wasm link tests need a Wasm-capable clang and wasm-ld or rust-lld"
        );
        return;
    }
    let dir = NativeScratch::create().unwrap();
    let source = r#"__attribute__((export_name("answer"))) long long answer(void) { return 42; }"#;
    fs::write(dir.join("answer.c"), source).unwrap();
    for lto in [LtoMode::None, LtoMode::Thin] {
        let object = if lto == LtoMode::None {
            compile_entry_object_for_target(source, false, target, &dir).unwrap()
        } else {
            let out = Command::new(clang_binary())
                .args(["-target", target.triple, "-O3", "-flto=thin", "-c"])
                .arg(dir.join("answer.c"))
                .arg("-o")
                .arg(dir.join("thin.o"))
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            fs::read(dir.join("thin.o")).unwrap()
        };
        let bin = dir.join("answer.wasm");
        link_native_for_target(
            LinkInputs {
                entry: NativeEntry::None,
                object: &object,
                runtime: None,
                runtime_archive: None,
                strip: false,
            },
            target,
            lto,
            "-O3",
            &bin,
            &dir,
            &CrossLinkConfig::default(),
        )
        .unwrap();
        assert!(fs::read(&bin).unwrap().starts_with(b"\0asm\x01\0\0\0"));
        #[cfg(unix)]
        if lto == LtoMode::Thin {
            // Model an LLD that cannot read this Clang's bitcode. It must
            // receive a real lowered object on the second invocation.
            fs::create_dir(dir.join("real")).unwrap();
            symlink(
                discover_lld_for_target(target).unwrap(),
                dir.join("real/wasm-ld"),
            )
            .unwrap();
            let config = CrossLinkConfig {
                linker: Some(fixture_linker(&dir, "wasm-ld")),
                sysroot: None,
            };
            let fallback_bin = dir.join("fallback.wasm");
            link_native_for_target(
                LinkInputs {
                    entry: NativeEntry::None,
                    object: &object,
                    runtime: None,
                    runtime_archive: None,
                    strip: false,
                },
                target,
                lto,
                "-O3",
                &fallback_bin,
                &dir,
                &config,
            )
            .unwrap();
            assert!(
                fs::read(fallback_bin)
                    .unwrap()
                    .starts_with(b"\0asm\x01\0\0\0")
            );
        }
        if Command::new("node")
            .arg("--version")
            .output()
            .is_ok_and(|out| out.status.success())
        {
            let js = "const m=new WebAssembly.Module(require('node:fs').readFileSync(process.argv[1])); const e=new WebAssembly.Instance(m).exports; if(e.answer()!==42n||!(e.memory instanceof WebAssembly.Memory)) process.exitCode=1;";
            assert!(
                Command::new("node")
                    .args(["-e", js])
                    .arg(&bin)
                    .status()
                    .unwrap()
                    .success()
            );
        } else {
            assert!(
                std::env::var_os("TROUT_REQUIRE_WASM_TESTS").is_none(),
                "Node.js is required by Wasm CI"
            );
        }
    }
}
