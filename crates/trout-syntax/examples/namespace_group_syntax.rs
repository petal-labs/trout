//! Phase probe shared by both revisions in benchmarks/namespace_groups.py.
use std::{env, fs, hint::black_box, time::Instant};
use trout_syntax::{format_file, parse_source};

fn main() {
    let path = env::args_os().nth(1).expect("source path");
    let source = fs::read_to_string(path).unwrap();
    let start = Instant::now();
    let result = parse_source(black_box(&source));
    let parse_ns = start.elapsed().as_nanos();
    match result {
        Ok(ast) => {
            let start = Instant::now();
            let formatted = format_file(black_box(&ast));
            let format_ns = start.elapsed().as_nanos();
            black_box(&formatted);
            let reparsed = parse_source(&formatted).unwrap();
            assert_eq!(format_file(&reparsed), formatted);
            let bindings = |ast: &trout_syntax::SourceFile| {
                ast.imports
                    .iter()
                    .map(|i| (i.path.display_str(), i.alias.clone(), i.reexport))
                    .collect::<Vec<_>>()
            };
            assert_eq!(bindings(&ast), bindings(&reparsed));
            println!("ok {parse_ns} {format_ns} {}", ast.imports.len());
        }
        Err(e) => println!("error {parse_ns} {} {}", e.span.start, e.span.end),
    }
}
