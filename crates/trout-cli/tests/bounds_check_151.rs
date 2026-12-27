//! Index bounds semantics across the MIR interpreter, Cranelift and LLVM (#151):
//! negative, `== len` and `> len` indexes trap with code 105; in-range indexes succeed.

use std::{fs, process::Command};
use trout_llvm::NativeScratch;
use trout_mir::{interp::run_mir_main, lower_to_mir};
use trout_syntax::parse_source;

fn program(index: &str) -> String {
    format!(
        r#"fn at(xs: Slice[i64], i: i64) -> i64 {{
    xs[i]
}}

fn main() -> i64 ! IO {{
    let xs: Slice[i64] = [10, 20, 30, 40]
    let v = at(xs, {index})
    println(v)
    0
}}
"#
    )
}

#[test]
fn index_bounds_match_across_interp_cranelift_and_llvm() {
    // (index expression, expected value; None means trap 105). len == 4.
    let cases: [(&str, Option<i64>); 7] = [
        ("0", Some(10)),
        ("3", Some(40)),
        ("0 - 1", None),
        ("4", None),
        ("9", None),
        ("0 - 9223372036854775807 - 1", None),
        ("9223372036854775807", None),
    ];
    let scratch = NativeScratch::create().unwrap();
    for (index, expected) in cases {
        let src = program(index);
        let mir = lower_to_mir(
            "bounds",
            &[parse_source(&src).unwrap()],
            &Default::default(),
        )
        .unwrap();
        let interp = run_mir_main(&mir, 1_000_000);
        match expected {
            Some(v) => {
                let out = interp.unwrap_or_else(|e| panic!("interp `{index}`: {e:?}"));
                assert_eq!(
                    String::from_utf8(out.stdout_bytes).unwrap(),
                    format!("{v}\n"),
                    "interp `{index}`"
                );
            }
            None => {
                let err = interp.expect_err(&format!("interp `{index}` must trap"));
                assert!(
                    err.message.contains("trout_rt_trap(105)"),
                    "interp `{index}`: {}",
                    err.message
                );
            }
        }
        let file = scratch.join("bounds.tr");
        fs::write(&file, &src).unwrap();
        for args in [
            &["run", "--allow-unverified", "--backend", "cranelift"][..],
            &["run", "--allow-unverified", "--release"][..],
        ] {
            let out = Command::new(env!("CARGO_BIN_EXE_trout"))
                .args(args)
                .arg(&file)
                .output()
                .unwrap();
            match expected {
                Some(v) => {
                    assert!(
                        out.status.success(),
                        "{args:?} `{index}`: {}",
                        String::from_utf8_lossy(&out.stderr)
                    );
                    assert_eq!(
                        String::from_utf8_lossy(&out.stdout),
                        format!("{v}\n"),
                        "{args:?} `{index}`"
                    );
                }
                None => assert_eq!(out.status.code(), Some(105), "{args:?} `{index}`"),
            }
        }
    }
}

/// Child pools from `try_split` start at arbitrary byte offsets; i64 slices allocated in them
/// must still be aligned by absolute address and behave identically on every backend.
#[test]
fn unaligned_child_pool_slices_match_across_interp_cranelift_and_llvm() {
    let src = r#"@unverified
fn main() -> i64 ! IO {
    pool p = StackPool::fixed(1024)
    let (mut a, mut b) = match p.try_split(5, 400) {
        Ok(v) => v,
        Err(_) => return 1,
    }
    let mut xs = b.alloc_slice[i64](4, 7)
    let mut ys = b.alloc_slice[i64](3, 11)
    xs[1] = 9
    xs[3] = 0 - 4
    ys[2] = 100
    println(xs[0])
    println(xs[1])
    println(xs[3])
    println(ys[0])
    println(ys[2])
    println(xs[0] + xs[1] + xs[3] + ys[0] + ys[2])
    0
}
"#;
    let expected = "7\n9\n-4\n11\n100\n123\n";
    let mir = lower_to_mir("split", &[parse_source(src).unwrap()], &Default::default()).unwrap();
    let out = run_mir_main(&mir, 1_000_000).unwrap_or_else(|e| panic!("interp: {e:?}"));
    assert_eq!(
        String::from_utf8(out.stdout_bytes).unwrap(),
        expected,
        "interp"
    );
    let scratch = NativeScratch::create().unwrap();
    let file = scratch.join("split.tr");
    fs::write(&file, src).unwrap();
    for args in [
        &["run", "--allow-unverified", "--backend", "cranelift"][..],
        &["run", "--allow-unverified", "--release"][..],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .args(args)
            .arg(&file)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), expected, "{args:?}");
    }
}
