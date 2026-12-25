//! Exercise every official extended grapheme test row through an importing client.
use std::{fs, process::Command};
use trout_llvm::NativeScratch;

#[test]
fn unicode_17_grapheme_break_conformance_on_both_native_backends() {
    let dir = NativeScratch::create().unwrap();
    let source = dir.join("graphemes.tr");
    let vectors = include_str!("fixtures/unicode-graphemes.txt").trim_end();
    let client = include_str!("fixtures/unicode-graphemes.tr");
    fs::write(
        &source,
        format!("{client}\nfn vectors() -> Str {{ {vectors:?} }}\n"),
    )
    .unwrap();
    for flags in [&["--backend", "cranelift"][..], &["--release"][..]] {
        let output = Command::new(env!("CARGO_BIN_EXE_trout"))
            .arg("run")
            .args(flags)
            .arg(&source)
            .output()
            .unwrap();
        assert!(output.status.success(), "{flags:?}: {output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "766");
    }
}
