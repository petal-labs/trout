//! Timed phases for benchmarks/namespace_resolve.py. The declaration index uses original ASTs.
use std::{env, hint::black_box, path::PathBuf, time::Instant};
use trout_check::{identity::IndexContext, manifest::discover_modules, stdlib::link_local};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let show_bindings =
        env::args_os().nth(2).as_deref() == Some(std::ffi::OsStr::new("--bindings"));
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
    let (units, imports) = link_local(
        discovered.units,
        &entry,
        if show_bindings { "<loose>" } else { "probe" },
    )?;
    let binding = start.elapsed();
    black_box((&units, &imports));
    if show_bindings {
        let ctx = IndexContext::loose(&entry);
        for (name, targets) in &imports.imports()[&entry.canonicalize()?] {
            for t in targets {
                let id = t.declaration_id(&ctx).ok_or("expected a declaration")?;
                println!("{name} {:?}", id.encode());
            }
        }
        return Ok(());
    }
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
