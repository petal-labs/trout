//! Opt-in network check of the live `trout:public` feed.
//!
//! Run with `cargo test -p trout-registry --test live_feed -- --ignored`. It anchors a
//! client on the committed root 1 (`registry/trout-public/1.root.json`) and refreshes
//! `registry.json` from GitHub Pages over HTTPS with `curl`.

use std::path::PathBuf;

use trout_registry::client::RegistryClient;
use trout_registry::encoding::SystemClock;
use trout_registry::state::StateDir;
use trout_registry::transport::{CurlTransport, Transport};

const FEED_URL: &str = "https://petal-labs.github.io/trout-index/";

fn anchor(name: &str) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../registry/trout-public")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

#[test]
#[ignore = "needs network access to the live trout:public feed"]
fn live_feed_bootstrap() {
    let state = std::env::temp_dir().join(format!("trout-live-feed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&state);
    let origin: Box<dyn Transport> = Box::new(CurlTransport::new(FEED_URL).unwrap());
    let mut client = RegistryClient::new(
        "trout:public",
        &anchor("1.root.json"),
        &anchor("1.root.json.sig"),
        vec![origin],
        StateDir::new(&state),
        SystemClock,
    )
    .expect("root 1 verifies as the trout:public anchor");
    let registry = client
        .refresh_registry()
        .expect("the live registry.json verifies under root 1");
    assert_eq!(registry.registry_id, "trout:public");
    assert!(registry.generation >= 1);
    assert!(registry.root_version >= 1);
    let _ = std::fs::remove_dir_all(&state);
}
