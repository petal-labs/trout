//! Detached Ed25519 threshold signatures over exact document bytes.
//!
//! A `.sig` file is canonical JSON:
//! `{"signatures":[{"keyid":"<hex sha256 of raw key>","sig":"<base64>"}]}`.

use crate::encoding::{b64_decode, b64_encode, hex_encode};
use crate::error::{ErrorKind, Result, err};
use crate::json::{Value, obj, parse_document, s};
use crate::model::{Fields, KeySet};
use ed25519_dalek::{Signature, VerifyingKey};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

/// The key ID of a raw Ed25519 public key: lowercase hex SHA-256 of its 32 bytes.
pub fn key_id(key: &[u8; 32]) -> String {
    hex_encode(&Sha256::digest(key))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SigEntry {
    pub keyid: String,
    pub sig: [u8; 64],
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SigFile {
    pub signatures: Vec<SigEntry>,
}

impl SigFile {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let v = parse_document(bytes)?;
        let f = Fields::new("signature file", &v)?;
        let mut signatures = Vec::new();
        for e in f.array("signatures")? {
            let ef = Fields::new("signatures", e)?;
            let raw = b64_decode(ef.str("sig")?)?;
            let Ok(sig) = <[u8; 64]>::try_from(raw.as_slice()) else {
                return err(ErrorKind::Schema, "Ed25519 signatures must be 64 bytes");
            };
            signatures.push(SigEntry {
                keyid: ef.sha256("keyid")?,
                sig,
            });
        }
        Ok(Self { signatures })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        obj([(
            "signatures",
            Value::Array(
                self.signatures
                    .iter()
                    .map(|e| {
                        obj([
                            ("keyid", s(e.keyid.as_str())),
                            ("sig", s(b64_encode(&e.sig))),
                        ])
                    })
                    .collect(),
            ),
        )])
        .to_document_bytes()
    }
}

/// Counts distinct keys in `keys` with a valid signature over `message`.
pub fn count_valid(message: &[u8], sigs: &SigFile, keys: &KeySet) -> usize {
    let mut good = BTreeSet::new();
    for k in &keys.keys {
        let id = key_id(k);
        let Ok(vk) = VerifyingKey::from_bytes(k) else {
            continue;
        };
        for e in sigs.signatures.iter().filter(|e| e.keyid == id) {
            if vk
                .verify_strict(message, &Signature::from_bytes(&e.sig))
                .is_ok()
            {
                good.insert(id.clone());
            }
        }
    }
    good.len()
}

/// Requires at least `keys.threshold` distinct valid signatures over `message`.
pub fn verify_threshold(what: &str, message: &[u8], sigs: &SigFile, keys: &KeySet) -> Result<()> {
    let n = count_valid(message, sigs, keys);
    if n as u64 >= keys.threshold {
        Ok(())
    } else {
        err(
            ErrorKind::Signature,
            format!(
                "{what}: {n} valid signature(s), threshold is {}",
                keys.threshold
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn sign(k: &SigningKey, msg: &[u8]) -> SigEntry {
        SigEntry {
            keyid: key_id(&k.verifying_key().to_bytes()),
            sig: k.sign(msg).to_bytes(),
        }
    }

    #[test]
    fn threshold_counts_distinct_valid_keys() {
        let (a, b, c) = (key(1), key(2), key(3));
        let keys = KeySet {
            threshold: 2,
            keys: vec![a.verifying_key().to_bytes(), b.verifying_key().to_bytes()],
        };
        let msg = b"doc\n";
        let one = SigFile {
            signatures: vec![sign(&a, msg), sign(&a, msg)],
        };
        assert!(verify_threshold("x", msg, &one, &keys).is_err());
        let outsider = SigFile {
            signatures: vec![sign(&a, msg), sign(&c, msg)],
        };
        assert!(verify_threshold("x", msg, &outsider, &keys).is_err());
        let two = SigFile {
            signatures: vec![sign(&a, msg), sign(&b, msg)],
        };
        assert!(verify_threshold("x", msg, &two, &keys).is_ok());
        assert!(verify_threshold("x", b"other\n", &two, &keys).is_err());
        let round = SigFile::parse(&two.to_bytes()).unwrap();
        assert_eq!(round, two);
    }

    #[test]
    fn rejects_malformed_sig_files() {
        assert!(
            SigFile::parse(b"{\"signatures\":[{\"keyid\":\"x\",\"sig\":\"AA==\"}]}\n").is_err()
        );
        let bad_len = format!(
            "{{\"signatures\":[{{\"keyid\":\"{}\",\"sig\":\"AA==\"}}]}}\n",
            "a".repeat(64)
        );
        assert!(SigFile::parse(bad_len.as_bytes()).is_err());
    }
}
