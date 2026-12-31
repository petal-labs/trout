//! Measure the loose-file input path through database construction, before checking or indexing.
use std::{env, fs, time::Instant};
use trout_check::paths::unique_inputs;
use trout_db::TroutDb;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // A file list also permits the depth-16 fixture on hosts with short command lines.
    let list = fs::read_to_string(env::args_os().nth(1).ok_or("expected input list")?)?;
    let paths: Vec<_> = list.lines().map(str::to_owned).collect();
    let start = Instant::now();
    let mut db = TroutDb::new();
    let sources = unique_inputs(&paths)
        .into_iter()
        .map(|p| fs::read_to_string(p).map(|src| (p.clone(), src)))
        .collect::<Result<Vec<_>, _>>()?;
    db.set_files(sources)?;
    let ns = start.elapsed().as_nanos();
    println!("{} {ns}", db.parsed_entries().len());
    Ok(())
}
