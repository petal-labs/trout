//! Release records published to the real trout-index before cvc5 was removed still parse
//! and re-encode byte-for-byte.

use std::path::Path;
use trout_registry::json::{Value, parse_document};
use trout_registry::model::ReleaseRecord;

const LEGACY_PROFILE: &str =
    "cvc5 1.3.2;rlimit=500000;target=lp64-ieee754-strict-v0.1;kernel=trout-kernel-0.1.0";

fn record_bytes(version: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/trout-index/releases/trout-hello")
        .join(format!("{version}.json"));
    std::fs::read(path).unwrap()
}

#[test]
fn published_trout_hello_records_round_trip_exactly() {
    for version in ["0.1.0", "0.1.1"] {
        let bytes = record_bytes(version);
        let rec = match ReleaseRecord::parse(&bytes) {
            Ok(rec) => rec,
            Err(e) => panic!("trout-hello {version}: parse failed: {e}"),
        };
        assert_eq!(rec.name, "trout-hello");
        assert_eq!(rec.version, version);
        assert!(
            rec.verifier_profile == LEGACY_PROFILE,
            "trout-hello {version}: verifier_profile"
        );
        assert!(
            rec.to_bytes() == bytes,
            "trout-hello {version}: to_bytes differs from the published record"
        );

        // `proof_manifest` is not modelled: the published record carries it as null.
        let doc = parse_document(&bytes).unwrap();
        let fields = doc.as_object().unwrap();
        assert!(
            fields.get("proof_manifest") == Some(&Value::Null),
            "trout-hello {version}: proof_manifest"
        );
    }
}
