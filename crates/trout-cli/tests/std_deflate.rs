use std::path::Path;
use std::process::Command;
use trout_llvm::NativeScratch;

#[test]
fn deflate_zlib_gzip_interoperate_with_independent_encoders_and_decoders() {
    let scratch = NativeScratch::create().unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut reference = Command::new(if cfg!(windows) { "python" } else { "python3" });
    reference.arg(fixtures.join("deflate_reference.py"));
    for backend in ["cranelift", "llvm"] {
        let binary = scratch
            .join(backend)
            .with_extension(std::env::consts::EXE_EXTENSION);
        let mut build = Command::new(env!("CARGO_BIN_EXE_trout"));
        build.args(["build", "--bin", "--backend", backend]);
        if backend == "llvm" {
            build.arg("--release");
        }
        let result = build
            .arg("-o")
            .arg(&binary)
            .arg(fixtures.join("deflate.tr"))
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        reference.arg(binary);
    }
    let result = reference.output().unwrap();
    assert!(result.status.success(), "{result:?}");
}

mod wasm_support;

#[test]
fn pure_codecs_execute_in_mir_and_on_both_wasm_targets() {
    use std::{collections::BTreeMap, fs};
    use trout_check::{TargetProfile, stdlib};
    use trout_mir::{interp::run_mir_main, lower_to_mir};
    use trout_syntax::parse_source;

    let source = r#"
use std::compress::deflate
use std::encoding

fn main() -> i64 {
    pool p = StackPool::fixed(384)
    let original = match Bytes::from_str(mut p,"Tea for two. Tea for two.") {Ok(v)=>v,Err(_)=>return 1}
    let expected = match encoding::hex_decode(mut p,"789c0b494d5448cb2f522829cfd7530841e200006dbc0873") {Ok(v)=>v,Err(_)=>return 1}
    let mut raw = match Bytes::try_alloc(mut p,64,0) {Ok(v)=>v,Err(_)=>return 1}
    let mut dst = match Bytes::try_alloc(mut p,original.len,0) {Ok(v)=>v,Err(_)=>return 1}
    let capacity = dst.len
    assert_eq(deflate::decode(3,expected,mut dst,false,capacity),original.len)
    for kind in 2..5 {
        let n=deflate::encode(kind,original,mut raw,false)
        assert(n>0)
        let view=match core::view(raw,0,n){Some(v)=>v,None=>return 1}
        let limit=original.len
        assert_eq(deflate::decode(kind,view,mut dst,false,limit),original.len)
        for i in 0..original.len {assert_eq(core::octet(dst,i),core::octet(original,i))}
    }
    0
}
"#;
    let dir = NativeScratch::create().unwrap();
    let path = dir.join("pure.tr");
    fs::write(&path, source).unwrap();
    let files = stdlib::link(vec![(
        path.clone(),
        source.into(),
        parse_source(source).unwrap(),
    )])
    .unwrap()
    .into_iter()
    .map(|(_, _, f)| f)
    .collect::<Vec<_>>();
    let mir = lower_to_mir("deflate_vectors", &files, &BTreeMap::new()).unwrap();
    let result = run_mir_main(&mir, 15_000_000).expect("MIR reference execution");
    assert_eq!(result.ret_i64, 0);

    for target in [TargetProfile::WASM32_WASIP1, TargetProfile::WASM32_UNKNOWN] {
        if wasm_support::available(target) && wasm_support::runtime_available(target) {
            let result = Command::new(env!("CARGO_BIN_EXE_trout"))
                .args(["run", "--target", target.triple])
                .arg(&path)
                .output()
                .unwrap();
            assert!(result.status.success(), "{target:?}: {result:?}");
        }
    }
}
