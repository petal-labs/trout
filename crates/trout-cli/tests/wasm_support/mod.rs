//! Local installations can opt into Wasm integration tests. CI requires every prerequisite.
use std::{env, path::PathBuf, process::Command};
use trout_check::TargetProfile;
use trout_llvm::{clang_binary, discover_lld_for_target};

fn prerequisite(ok: bool, description: &str) -> bool {
    if !ok {
        assert!(
            env::var_os("TROUT_REQUIRE_WASM_TESTS").is_none(),
            "missing {description}"
        );
        eprintln!("skipping WebAssembly test: missing {description}");
    }
    ok
}

pub fn has_wasm_clang() -> bool {
    let targets = Command::new(clang_binary()).arg("--print-targets").output();
    prerequisite(
        targets.is_ok_and(|o| {
            o.status.success() && String::from_utf8_lossy(&o.stdout).contains("wasm32")
        }),
        "Clang WebAssembly backend",
    )
}

pub fn available(target: TargetProfile) -> bool {
    if !has_wasm_clang()
        || !prerequisite(
            discover_lld_for_target(target).is_some(),
            "wasm-ld or rust-lld",
        )
    {
        return false;
    }
    let runnable = |name: &str| {
        Command::new(name)
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    };
    if target.is_freestanding_wasm() {
        return prerequisite(runnable("node"), "Node.js");
    }

    runtime_available(target)
        && prerequisite(
            env::var_os("TROUT_WASM_RUNNER").is_some()
                || ["wasmtime", "wasmer", "node"].into_iter().any(runnable),
            "WASI runner",
        )
}

pub fn runtime_available(target: TargetProfile) -> bool {
    let suffix = target.triple.replace('-', "_").to_ascii_uppercase();
    let installed = env::var_os("TROUT_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|p| PathBuf::from(p).join(".trout")))
        .map(|p| p.join("sysroots").join(target.triple));
    let bundle = env::var_os(format!("TROUT_SYSROOT_{suffix}"))
        .map(PathBuf::from)
        .or(installed);
    let archived = env::var_os(format!("TROUT_RUNTIME_ARCHIVE_{suffix}"))
        .is_some_and(|p| PathBuf::from(p).is_file())
        || bundle.is_some_and(|p| {
            p.join("lib/libtrout_rt.a").is_file() || p.join("libtrout_rt.a").is_file()
        });
    prerequisite(archived, target.triple)
}
