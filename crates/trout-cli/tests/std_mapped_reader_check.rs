use std::{fs, process::Command};
use trout_llvm::NativeScratch;

#[test]
fn mapped_byte_readers_are_scoped_and_read_only_after_module_resolution() {
    let dir = NativeScratch::create().unwrap();
    let path = dir.join("client.tr");
    let check = |body: &str| {
        fs::write(&path, format!("use std::fs as files\n{body}")).unwrap();
        Command::new(env!("CARGO_BIN_EXE_trout"))
            .arg("check")
            .arg(&path)
            .output()
            .unwrap()
    };
    let valid = check(
        r#"
fn length(m: files::Mmap) -> i64 ! Mem { files::with_mapped_bytes(m, |b| b.len) }
fn first(m: files::Mmap) -> i64 ! Mem { files::with_mapped_bytes(m, |b| core::octet(b, 0)) }
fn sum(m: files::Mmap) -> i64 ! Mem {
    files::with_mapped_bytes(m, |b| {
        let mut total = 0
        for i in 0..b.len {
            total += match core::get(b,i) { Some(n)=>n as i64, None=>0 }
        }
        total
    })
}
"#,
    );
    assert!(valid.status.success(), "{valid:?}");
    for body in [
        r#"const RAW: fn(i64)->Bytes = core::fs_mmap_view
           fn bad(id: i64) -> Bytes ! Mem { RAW(id) }"#,
        r#"fn bad(id: i64) -> Bytes ! Mem { core::fs_mmap_view(id) }"#,
    ] {
        let res = check(body);
        assert!(
            !res.status.success()
                && String::from_utf8_lossy(&res.stderr).contains("mapping intrinsics are private"),
            "{res:?}"
        );
    }

    for body in [
        r#"fn bad(m: files::Mmap, read: fn(Bytes)->i64) -> i64 ! Mem { files::with_mapped_bytes(m,read) }"#,
        r#"fn bad(m: files::Mmap) -> i64 ! Mem { files::with_mapped_bytes(m,|b| { let copy=b copy.len }) }"#,
        r#"fn bad(m: files::Mmap) -> i64 ! Mem { files::with_mapped_bytes(m,|b| { let _=core::set(mut b,0,1 as u8) 0 }) }"#,
        r#"fn bad(m: files::Mmap) -> i64 ! Mem { files::with_mapped_bytes(m,|b| { b.len=9 0 }) }"#,
        r#"fn bad(m: files::Mmap) -> i64 ! Mem { files::with_mapped_bytes(m,|b| { let inner=|i|core::octet(b,i) inner(0) }) }"#,
        r#"fn bad(m: files::Mmap,i:i64) -> i64 ! Mem { files::with_mapped_bytes(m,|b|core::octet(b,i)) }"#,
        r#"fn bad(move m: files::Mmap) -> i64 ! Mem { files::with_mapped_bytes(m,|b| { let _=m.close() core::octet(b,0) }) }"#,
        r#"fn spare(b: Bytes)->i64 { b.len } fn bad(m: files::Mmap) -> i64 ! Mem { files::with_mapped_bytes(m,spare) }"#,
        r#"fn pass(b: Bytes)->i64 { b.len } fn bad(m: files::Mmap) -> i64 ! Mem { files::with_mapped_bytes(m,|b|pass(b)) }"#,
    ] {
        let res = check(body);
        assert!(
            !res.status.success()
                && String::from_utf8_lossy(&res.stderr).contains("capture-free callback"),
            "{body}: {res:?}"
        );
    }
    for body in [
        r#"fn bad() { let f=files::with_mapped_bytes }"#,
        r#"const READER:fn(files::Mmap,fn(Bytes)->i64)->i64=files::with_mapped_bytes
           fn bad(m: files::Mmap) -> i64 ! Mem { READER(m, |b|b.len) }"#,
        r#"fn bad(m: files::Mmap) -> i64 ! Mem { let f=files::with_mapped_bytes f(m, |b| b.len) }"#,
    ] {
        let res = check(body);
        assert!(
            !res.status.success()
                && String::from_utf8_lossy(&res.stderr).contains("must be called directly"),
            "{body}: {res:?}"
        );
    }
}
