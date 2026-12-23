//! Opt-in network check of the live `trout:public` feed.
//!
//! Run with `cargo test -p trout-registry --test live_feed -- --ignored`. The tests anchor
//! a client on the committed root 1 (`registry/trout-public/1.root.json`) and read the
//! feed from GitHub Pages over HTTPS with `curl`.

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

/// A client anchored on root 1 with a fresh state directory (removed by the caller).
fn client(label: &str) -> (RegistryClient<SystemClock>, PathBuf) {
    let state = std::env::temp_dir().join(format!("trout-live-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&state);
    let origin: Box<dyn Transport> = Box::new(CurlTransport::new(FEED_URL).unwrap());
    let client = RegistryClient::new(
        "trout:public",
        &anchor("1.root.json"),
        &anchor("1.root.json.sig"),
        vec![origin],
        StateDir::new(&state),
        SystemClock,
    )
    .expect("root 1 verifies as the trout:public anchor");
    (client, state)
}

#[test]
#[ignore = "needs network access to the live trout:public feed"]
fn live_feed_bootstrap() {
    let (mut client, state) = client("feed");
    let registry = client
        .refresh_registry()
        .expect("the live registry.json verifies under root 1");
    assert_eq!(registry.registry_id, "trout:public");
    assert!(registry.generation >= 1);
    assert!(registry.root_version >= 1);
    let _ = std::fs::remove_dir_all(&state);
}

/// The archive digest of `trout-hello 0.1.0`, as `trout publish --dry-run` printed it
/// locally before the release: the CI build reproduced it byte for byte.
const TROUT_HELLO_0_1_0_ARCHIVE: &str =
    "aeb2d572ff0cfaf3436bafaa83c90caf1a71df2765dce911fe7b99855c591a81";

#[test]
#[ignore = "needs network access to the live trout:public feed"]
fn live_trout_hello_resolves() {
    let (mut client, state) = client("hello");
    client.refresh_registry().expect("registry.json verifies");
    let list = client
        .resolve("trout-hello")
        .expect("the trout-hello version list verifies");
    assert!(
        list.entries.iter().any(|e| e.version == "0.1.0"),
        "trout-hello 0.1.0 is listed"
    );
    let release = client
        .release("trout-hello", "0.1.0")
        .expect("the 0.1.0 record and its Sigstore bundle verify");
    assert_eq!(release.record.name, "trout-hello");
    assert_eq!(
        release.evidence.identity,
        "https://github.com/petal-labs/trout-hello/.github/workflows/publish.yml@refs/tags/v0.1.0"
    );
    assert_eq!(
        release.evidence.issuer,
        "https://token.actions.githubusercontent.com"
    );
    assert_eq!(release.record.archive.sha256, TROUT_HELLO_0_1_0_ARCHIVE);
    let archive = client
        .fetch_blob(&release.record.archive)
        .expect("the archive matches the signed size and digest");
    assert_eq!(archive.len() as u64, release.record.archive.size);
    assert_eq!(release.record.proof_counts.obligations, 2);
    let _ = std::fs::remove_dir_all(&state);
}
