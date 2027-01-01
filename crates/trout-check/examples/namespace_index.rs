//! Microbenchmark entry for benchmarks/namespace_index.py. Parsing precedes the timed region.
use std::{
    collections::BTreeMap,
    env, fs,
    hint::black_box,
    path::{Path, PathBuf},
    time::Instant,
};
use trout_check::{
    identity::{DeclarationId, IndexContext},
    pkg::bind::{BoundUnit, link_packages},
};
use trout_core::Sha256;
use trout_syntax::parse_source;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args().skip(1);
    let mode = args.next().ok_or("expected mode")?;
    let list = fs::read_to_string(args.next().ok_or("expected file list")?)?;
    let ctx = IndexContext::loose(Path::new("main.tr"));
    let mut units = Vec::new();
    for name in list.lines() {
        let source = fs::read_to_string(name)?;
        let ast = parse_source(&source).map_err(|e| e.message)?;
        units.push(BoundUnit {
            path: PathBuf::from(name),
            source,
            ast,
            module_key: if name == "main.tr" {
                "<loose>".into()
            } else {
                format!(
                    "<loose>::{}",
                    name.trim_end_matches(".tr").replace('/', "::")
                )
            },
            is_dependency: false,
            dep_aliases: BTreeMap::new().into(),
        });
    }
    let start = Instant::now();
    match mode.as_str() {
        "setup" => {
            black_box(&units);
            println!("0");
        }
        "binder" => {
            let bound = link_packages(units)?;
            let ns = start.elapsed().as_nanos();
            black_box(bound);
            println!("{ns}");
        }
        "index" | "index-only" => {
            let idx = ctx.index_parsed(units.iter().map(|u| (u.path.as_path(), &u.ast)))?;
            let ns = start.elapsed().as_nanos();
            if !idx.conflicts().is_empty() {
                return Err("unexpected duplicate".into());
            }
            if mode == "index-only" {
                black_box(idx);
                println!("{ns}");
                return Ok(());
            }
            let rows = idx.declarations();
            let lookup = Instant::now();
            for _ in 0..20 {
                for r in rows {
                    let h = idx
                        .find_member(
                            black_box(r.module),
                            &r.id.name.owner,
                            r.id.name.space,
                            &r.id.name.name,
                        )
                        .ok_or("missing declaration")?;
                    black_box(idx.get(h).ok_or("invalid handle")?);
                }
            }
            let lookup_ns = lookup.elapsed().as_nanos();
            let mut keys = Vec::with_capacity(rows.len());
            for row in rows {
                let encoded = row.id.encode();
                if DeclarationId::decode(&encoded).as_ref() != Some(&row.id) {
                    return Err("identity round trip".into());
                }
                keys.push(encoded);
            }
            keys.sort_unstable();
            let mut hash = Sha256::new();
            for key in keys {
                hash.update(&key);
            }
            println!("{ns} {lookup_ns} {} {}", rows.len(), hash.finalize_hex());
        }
        _ => return Err("unknown benchmark mode".into()),
    }
    Ok(())
}
