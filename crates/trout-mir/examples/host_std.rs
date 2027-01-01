//! Run portable std tests before a native object writer and linker are available.
use std::{collections::BTreeMap, path::Path};
use trout_mir::{interp::run_mir_fn_with_files, lower_to_mir_with_tests};
use trout_runtime::standard_io::FileTable;
use trout_syntax::{ast::TopItemKind, parse_source};

fn main() {
    // Debug builds lower the standard library recursively. Use the CLI's stack size
    // on every host, because Windows gives the main thread only 1 MiB.
    std::thread::Builder::new()
        .name("host-std".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(run)
        .unwrap()
        .join()
        .unwrap();
}

fn run() {
    let modules = ["fs", "path", "io", "env", "process", "time", "rand"];
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../std");
    let inputs = modules
        .iter()
        .map(|name| {
            let path = root.join(format!("{name}.tr"));
            let source = std::fs::read_to_string(&path).unwrap();
            let file = parse_source(&source).unwrap();
            (path, source, file)
        })
        .collect();
    let files: Vec<_> = trout_check::stdlib::link(inputs)
        .unwrap()
        .into_iter()
        .map(|(_, _, file)| file)
        .collect();
    let mir = lower_to_mir_with_tests("host", &files, &BTreeMap::new()).unwrap();
    let mut count = 0;
    for file in &files[..modules.len()] {
        assert!(file.bundled_std);
        for item in &file.items {
            if let TopItemKind::Fn(decl) = &item.kind
                && trout_check::is_test_attrs(&item.attrs)
            {
                let name = format!("trout_{}", decl.sig.name);
                println!("Running {name}");
                let simulated = item.attrs.iter().any(|a| a.name == "sim_test");
                let mut table = if simulated {
                    FileTable::simulated()
                } else {
                    FileTable::default()
                };
                run_mir_fn_with_files(&mir, &name, &[], 1_000_000_000, &mut table).unwrap();
                count += 1;
            }
        }
    }
    assert!(count > 0);
    println!("Passed {count} portable host tests");
}
