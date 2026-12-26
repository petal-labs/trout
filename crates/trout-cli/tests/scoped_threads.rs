//! Exercise scoped native workers, deterministic synchronization, and capture diagnostics.
mod wasm_support;

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};
use trout_check::TargetProfile;
use trout_llvm::NativeScratch;

fn project(source: &str) -> NativeScratch {
    let dir = NativeScratch::create().unwrap();
    fs::write(
        dir.join("trout.toml"),
        "[package]\nname = \"scoped\"\nversion = \"0.1.0\"\nentry = \"main.tr\"\n",
    )
    .unwrap();
    fs::write(dir.join("main.tr"), source).unwrap();
    dir
}
fn trout(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_trout"))
        .current_dir(dir)
        .args(args)
        .env_remove("TROUT_STD_PATH")
        .output()
        .unwrap()
}
#[test]
fn native_rendezvous_and_deterministic_replay() {
    let dir = project(include_str!("fixtures/scoped_threads.tr"));
    for backend in ["cranelift", "llvm"] {
        let native = trout(&dir, &["run", "--backend", backend]);
        assert!(native.status.success(), "{backend}: {native:?}");
        let sim = trout(
            &dir,
            &["test", "--trace", "--seed", "91", "--backend", backend],
        );
        assert!(sim.status.success(), "{backend}: {sim:?}");
        let trace = String::from_utf8(sim.stdout).unwrap();
        assert!(
            trace.contains("thread.park 0 1") && trace.contains("thread.scope.join"),
            "{trace}"
        );
    }
    let project = trout_check::resolve_project(&dir).unwrap();
    let units: Vec<_> = project.files.into_iter().map(|(_, _, ast)| ast).collect();
    let mir = trout_mir::lower_to_mir("scoped_threads", &units, &Default::default()).unwrap();
    let mut runtime = trout_runtime::SimRuntime::seeded(91);
    let result = trout_mir::interp::run_mir_fn_with_files(
        &mir,
        "trout_main",
        &[],
        2_000_000,
        runtime.files_mut(),
    )
    .unwrap();
    assert_eq!(result.ret_i64, 0);
    assert_eq!(runtime.files_mut().active(), 0);
}
#[test]
fn worker_captures_capabilities_and_handles_are_checked() {
    for (source, message) in [
        (
            "fn job(x:i64)->i64 { x }\nfn main()->i64 { let _ = thread::scope(job,1,job,2)\n0 }",
            "Thread",
        ),
        (
            "fn job(x:i64)->i64 { x }\nfn main()->i64 ! Thread { let hidden=5\n let _=thread::scope(|x| x+hidden,0,job,2)\n0 }",
            "take captured values explicitly",
        ),
        (
            "struct View { b:Bytes }\nfn job(x:View)->i64 { x.b.len }\nfn f(b:Bytes) ! Thread { let v=View{b:b}\nlet _=thread::scope(job,v,job,v) }",
            "thread inputs and results",
        ),
        (
            "fn f(b:Bytes) ! Thread {pool p=StackPool::fixed(64)\nlet _=thread::mutex(mut p,b)}",
            "synchronized payload",
        ),
        (
            "fn ambient(n:i64)->i64 ! IO {println(n)\nn}\nfn f() ! Thread,IO {let _=thread::scope(ambient,1,ambient,2)}",
            "worker-local memory effects",
        ),
        (
            "fn bad() -> thread::AtomicI64 { thread::AtomicI64 {handle:1} }",
            "synchronization state is private",
        ),
        (
            "fn bad(x:thread::AtomicI64)->i64 {x.handle}",
            "synchronization state is private",
        ),
        (
            "fn bad() -> i64 ! Thread { core::thread_supported() }",
            "thread intrinsics must be accessed through std::thread",
        ),
        (
            "struct Payload {n:i64}\nimpl Payload {fn read(self)->i64 ! Clock {self.n}}\nfn job(p:Payload)->i64 {p.n}\nfn f(input:Payload) ! Thread,Clock {let _=thread::scope(|p|p.read(),input,job,input)}",
            "ambient host effects",
        ),
        (
            "fn job(n:i64)->i64 {n}\nfn f() ! Thread {let mut n=0\nlet _=thread::scope_into(job,1,mut n,job,2,mut n)}",
            "MVS disjointness violation",
        ),
    ] {
        let dir = project(&format!("use std::thread\n{source}"));
        let checked = trout(&dir, &["check"]);
        let stderr = String::from_utf8_lossy(&checked.stderr);
        assert!(
            !checked.status.success() && stderr.contains(message),
            "{source}: {checked:?}"
        );
    }
}
#[test]
fn workers_cannot_return_a_handle_from_a_local_pool() {
    let dir = project(
        r#"use std::thread
fn escape(fallback:thread::AtomicI64)->thread::AtomicI64 ! Thread {
    pool inner=StackPool::fixed(128)
    match thread::atomic_i64(mut inner,9){Ok(v)=>v,Err(_)=>fallback}
}
fn identity(n:i64)->i64{n}
fn main()->i64 ! Thread {
    pool p=StackPool::fixed(128)
    let source=match thread::atomic_i64(mut p,1){Ok(s)=>s,Err(_)=>return 1}
    let mut out=source
    let mut y=0
    let _=thread::scope_into(escape,source,mut out,identity,0,mut y)
    0
}"#,
    );
    let out = trout(&dir, &["build", "--bin", "-o", "app"]);
    assert!(
        !out.status.success()
            && String::from_utf8_lossy(&out.stderr).contains("escapes its owner's lexical scope"),
        "{out:?}"
    );
}

#[test]
fn generic_io_bounds_retain_the_spec_effects_until_instantiation() {
    let dir = project(
        r#"use std::thread
use std::io
fn transfer[R:io::Read,W:io::Write](mut r:R,mut w:W,mut scratch:Bytes)->Result[i64,io::IoError] {
    let _=r.read(mut scratch)?
    w.write(scratch)
}
fn main()->i64 {0}"#,
    );
    let out = trout(&dir, &["check"]);
    assert!(out.status.success(), "{out:?}");
    let dir = project(
        r#"use std::thread
spec Probe {fn sample(self)->i64}
struct Local {n:i64}
impl Probe for Local {fn sample(self)->i64 ! Thread {if thread::supported(){self.n}else{0}}}
fn sample[P:Probe](p:P)->i64 {p.sample()}
fn main()->i64 {sample(Local{n:4})}"#,
    );
    let out = trout(&dir, &["check"]);
    assert!(
        !out.status.success() && String::from_utf8_lossy(&out.stderr).contains("requires ! Thread"),
        "{out:?}"
    );
}

#[test]
fn wasm_reports_unsupported_before_allocating_or_invoking_workers() {
    let dir = project(
        r#"use std::thread
fn worker(x:i64)->i64 { assert(false)
    x }
pub fn main()->i64 ! Thread {
    pool p=StackPool::fixed(128)
    if thread::supported(){return 1}
    if !match thread::atomic_i64(mut p,9){Err(thread::Unsupported)=>true,_=>false}{return 2}
    if !match thread::scope(worker,1,worker,2){Err(thread::Unsupported)=>true,_=>false}{return 3}
    if p.remaining()!=128{return 4}
    0
}"#,
    );
    for target in [TargetProfile::WASM32_UNKNOWN, TargetProfile::WASM32_WASIP1] {
        if wasm_support::available(target) && wasm_support::runtime_available(target) {
            let out = trout(&dir, &["run", "--target", target.triple]);
            assert!(out.status.success(), "{target:?}: {out:?}");
        }
    }
}
