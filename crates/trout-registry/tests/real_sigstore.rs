//! Wire-format compatibility with a real Sigstore (staging) v0.3 bundle.

use std::path::Path;
use trout_registry::ErrorKind;
use trout_registry::encoding::b64_decode;
use trout_registry::model::{RekorLog, SigstoreTrust};
use trout_registry::sigstore::verify_bundle;

fn asset(name: &str) -> Vec<u8> {
    std::fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/sigstore-staging")
            .join(name),
    )
    .unwrap()
}

fn trust(issuers: &[&str]) -> SigstoreTrust {
    let chain = String::from_utf8(asset("fulcio_chain.b64")).unwrap();
    let key = String::from_utf8(asset("rekor_key.b64")).unwrap();
    SigstoreTrust {
        fulcio_certs: chain.lines().map(|l| b64_decode(l).unwrap()).collect(),
        rekor_logs: vec![RekorLog {
            origin: "rekor.sigstage.dev - 8050909264565447525".into(),
            public_key_der: b64_decode(key.trim()).unwrap(),
        }],
        oidc_issuers: issuers.iter().map(|s| s.to_string()).collect(),
    }
}

#[test]
fn verifies_real_staging_bundle() {
    let artifact = asset("artifact.txt");
    let bundle = asset("artifact.txt.sigstore.json");
    // Learn the issuer first, then require it.
    let e = verify_bundle(&bundle, &artifact, &trust(&[])).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Certificate, "{e}");
    let issuer = e.message.split('`').nth(1).unwrap().to_string();
    let ev = verify_bundle(&bundle, &artifact, &trust(&[&issuer])).unwrap();
    assert_eq!(ev.signed_at, 1_712_085_549);
    assert_eq!(ev.log_index, 25_915_956);
    assert_eq!(ev.log_origin, "rekor.sigstage.dev - 8050909264565447525");
    assert!(!ev.identity.is_empty());
    assert!(issuer.starts_with("https://"), "{issuer}");

    // Any change to the artifact breaks verification.
    let mut other = artifact.clone();
    other.push(b'!');
    assert_eq!(
        verify_bundle(&bundle, &other, &trust(&[&issuer]))
            .unwrap_err()
            .kind,
        ErrorKind::Digest
    );

    // Backdating the integrated time breaks the signed entry timestamp.
    let text = String::from_utf8(bundle.clone()).unwrap();
    assert!(text.contains("\"1712085549\""));
    let backdated = text.replace("\"1712085549\"", "\"1712085548\"");
    assert_eq!(
        verify_bundle(backdated.as_bytes(), &artifact, &trust(&[&issuer]))
            .unwrap_err()
            .kind,
        ErrorKind::Transparency
    );
}
