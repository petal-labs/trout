//! Timed phases for benchmarks/namespace_resolve.py. The declaration index uses original ASTs.
use std::{env, hint::black_box, path::PathBuf, time::Instant};
use trout_check::{identity::IndexContext, manifest::discover_modules, stdlib::link_local};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = PathBuf::from(env::args_os().nth(1).ok_or("expected source directory")?);
    let entry = root.join("main.tr");
    let start = Instant::now();
    let discovered = discover_modules(&entry, &root)?;
    let discovery = start.elapsed();
    let start = Instant::now();
    let index = IndexContext::loose(&entry)
        .index_parsed(discovered.units.iter().map(|(p, _, f)| (p.as_path(), f)))?;
    let indexing = start.elapsed();
    black_box(&index);
    let start = Instant::now();
    let (units, imports) = link_local(discovered.units, &entry, "probe")?;
    let binding = start.elapsed();
    black_box((&units, &imports));
    println!(
        "{} {} {} {} {} {}",
        discovery.as_nanos(),
        indexing.as_nanos(),
        binding.as_nanos(),
        units.len(),
        discovered.source_reads,
        discovered.cache_hits
    );
    Ok(())
}
