//! Benchmark resolved MIR lowering and execution for the #393 loose-file corpus.
use std::{path::PathBuf, time::Instant};
use trout_db::TroutDb;
use trout_mir::{interp::run_mir_main, lower_to_mir};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let entry = PathBuf::from(std::env::args_os().nth(1).ok_or("expected entry file")?);
    let db = TroutDb::from_loose_files(&entry, &[])?;
    let files = db.files();
    let start = Instant::now();
    let mut mir = lower_to_mir("benchmark", &files, &Default::default())?;
    mir.bind_origins(db.codegen_bindings()?);
    let lowering = start.elapsed();
    let start = Instant::now();
    let result = run_mir_main(&mir, 100_000).map_err(|e| format!("{e:?}"))?;
    let execution = start.elapsed();
    println!(
        "{} {} {}",
        lowering.as_nanos(),
        execution.as_nanos(),
        result.steps
    );
    for line in result.stdout {
        println!("{line}");
    }
    Ok(())
}
