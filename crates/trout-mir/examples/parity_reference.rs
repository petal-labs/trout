//! Run a self-contained fixture through the MIR interpreter for native CI comparisons.
use std::io::Write;
use trout_mir::{interp::run_mir_main, lower_to_mir};

fn main() {
    let path = std::env::args_os().nth(1).expect("fixture path");
    let source = std::fs::read_to_string(path).expect("read fixture");
    let file = trout_syntax::parse_source(&source).expect("parse fixture");
    let mir = lower_to_mir("parity", &[file], &Default::default()).expect("lower fixture");
    let result = run_mir_main(&mir, 2_000_000).expect("interpret fixture");
    std::io::stdout().write_all(&result.stdout_bytes).unwrap();
    std::io::stderr().write_all(&result.stderr_bytes).unwrap();
    std::process::exit(i32::try_from(result.ret_i64).unwrap());
}
