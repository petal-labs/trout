//! Regenerates the checked-in example feed:
//! `cargo run -p trout-registry --features testkit --example gen_fixtures -- <out-dir>`.

use trout_registry::testkit::Fixture;

fn main() -> std::io::Result<()> {
    let out = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "crates/trout-registry/tests/fixtures/feed".to_string());
    let out = std::path::Path::new(&out);
    if out.exists() {
        std::fs::remove_dir_all(out)?;
    }
    Fixture::example().write_to(out)?;
    println!("wrote example feed to {}", out.display());
    Ok(())
}
