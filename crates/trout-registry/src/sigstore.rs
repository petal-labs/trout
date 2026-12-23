//! Sigstore bundle verification for release records.
//!
//! Supports exactly the public-good default: a v0.3 bundle with a Fulcio leaf
//! certificate, a `messageSignature` over the artifact, and a Rekor v1 `hashedrekord`
//! entry carrying an RFC 6962 inclusion proof, a signed checkpoint and a signed entry
//! timestamp (SET). The SET authenticates the integrated time used as the signing time.

use crate::encoding::{UnixTime, b64_decode, hex_encode, pem_decode};
use crate::error::{ErrorKind, Result, err};
use crate::json::{self, int, obj, s};
use crate::model::{Fields, IdentityKind, RekorLog, SigstoreTrust};
use p256::ecdsa::signature::hazmat::PrehashVerifier;
use p256::pkcs8::DecodePublicKey;
use sha2::{Digest, Sha256, Sha384};
use x509_cert::Certificate;
use x509_cert::der::asn1::Utf8StringRef;
use x509_cert::der::{Decode, Encode};
use x509_cert::ext::pkix::name::GeneralName;
use x509_cert::ext::pkix::{BasicConstraints, ExtendedKeyUsage, SubjectAltName};

pub const BUNDLE_MEDIA_TYPE: &str = "application/vnd.dev.sigstore.bundle.v0.3+json";
pub const OID_ECDSA_SHA256: &str = "1.2.840.10045.4.3.2";
pub const OID_ECDSA_SHA384: &str = "1.2.840.10045.4.3.3";
pub const OID_CODE_SIGNING: &str = "1.3.6.1.5.5.7.3.3";
pub const OID_FULCIO_ISSUER_V2: &str = "1.3.6.1.4.1.57264.1.8";
pub const OID_FULCIO_ISSUER_V1: &str = "1.3.6.1.4.1.57264.1.1";
const MAX_CHAIN_DEPTH: usize = 4;

/// What a verified bundle establishes about the signer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SigstoreEvidence {
    /// The certificate identity: a workflow URI or a signer's email address.
    pub identity: String,
    /// Whether `identity` is a URI or an email address.
    pub identity_kind: IdentityKind,
    /// The OIDC issuer recorded in the certificate.
    pub issuer: String,
    /// The Rekor integrated time, authenticated by the SET.
    pub signed_at: UnixTime,
    pub log_index: u64,
    pub log_origin: String,
}

#[derive(Debug, Clone)]
struct TlogEntry {
    log_index: u64,
    log_key_id: Vec<u8>,
    integrated_time: i64,
    set: Vec<u8>,
    proof_index: u64,
    tree_size: u64,
    root_hash: Vec<u8>,
    hashes: Vec<Vec<u8>>,
    checkpoint: String,
    body: Vec<u8>,
}

#[derive(Debug, Clone)]
struct Bundle {
    cert_der: Vec<u8>,
    digest: Vec<u8>,
    signature: Vec<u8>,
    tlog: Vec<TlogEntry>,
}

/// Protobuf JSON encodes int64 as a decimal string.
fn pb_int(f: &Fields<'_>, key: &str) -> Result<u64> {
    let v = f.str(key)?;
    match v.parse::<u64>() {
        Ok(n) if n.to_string() == v => Ok(n),
        _ => err(
            ErrorKind::Schema,
            format!("bundle: `{key}` must be a decimal string"),
        ),
    }
}

fn parse_bundle(bytes: &[u8]) -> Result<Bundle> {
    let v = json::parse(bytes)?;
    let f = Fields::new("sigstore bundle", &v)?;
    let media = f.str("mediaType")?;
    if media != BUNDLE_MEDIA_TYPE {
        return err(
            ErrorKind::Unsupported,
            format!(
                "unsupported Sigstore bundle media type `{media}` (expected `{BUNDLE_MEDIA_TYPE}`)"
            ),
        );
    }
    let vm = f.object("verificationMaterial")?;
    let cert_der = b64_decode(vm.object("certificate")?.str("rawBytes")?)?;
    let mut tlog = Vec::new();
    for e in vm.array("tlogEntries")? {
        let ef = Fields::new("tlogEntries", e)?;
        let kv = ef.object("kindVersion")?;
        if kv.str("kind")? != "hashedrekord" || kv.str("version")? != "0.0.1" {
            return err(
                ErrorKind::Unsupported,
                "only hashedrekord 0.0.1 log entries are supported",
            );
        }
        let Some(promise) = ef.get("inclusionPromise") else {
            return err(
                ErrorKind::Transparency,
                "log entry has no signed entry timestamp",
            );
        };
        let Some(proof) = ef.get("inclusionProof") else {
            return err(ErrorKind::Transparency, "log entry has no inclusion proof");
        };
        let pf = Fields::new("inclusionProof", proof)?;
        let mut hashes = Vec::new();
        for h in pf.str_list("hashes")? {
            hashes.push(b64_decode(&h)?);
        }
        tlog.push(TlogEntry {
            log_index: pb_int(&ef, "logIndex")?,
            log_key_id: b64_decode(ef.object("logId")?.str("keyId")?)?,
            integrated_time: pb_int(&ef, "integratedTime")? as i64,
            set: b64_decode(
                Fields::new("inclusionPromise", promise)?.str("signedEntryTimestamp")?,
            )?,
            proof_index: pb_int(&pf, "logIndex")?,
            tree_size: pb_int(&pf, "treeSize")?,
            root_hash: b64_decode(pf.str("rootHash")?)?,
            hashes,
            checkpoint: pf.object("checkpoint")?.str("envelope")?.to_string(),
            body: b64_decode(ef.str("canonicalizedBody")?)?,
        });
    }
    if tlog.is_empty() {
        return err(
            ErrorKind::Transparency,
            "bundle has no transparency log entry",
        );
    }
    let ms = f.object("messageSignature")?;
    let md = ms.object("messageDigest")?;
    if md.str("algorithm")? != "SHA2_256" {
        return err(ErrorKind::Unsupported, "message digest must be SHA2_256");
    }
    Ok(Bundle {
        cert_der,
        digest: b64_decode(md.str("digest")?)?,
        signature: b64_decode(ms.str("signature")?)?,
        tlog,
    })
}

/// Verifies an ECDSA (P-256 or P-384) DER signature with the given SPKI DER key.
pub(crate) fn verify_ecdsa(spki_der: &[u8], prehash: &[u8], der_sig: &[u8]) -> bool {
    if let Ok(k) = p256::ecdsa::VerifyingKey::from_public_key_der(spki_der) {
        return p256::ecdsa::DerSignature::from_bytes(der_sig)
            .is_ok_and(|sig| k.verify_prehash(prehash, &sig).is_ok());
    }
    if let Ok(k) = p384::ecdsa::VerifyingKey::from_public_key_der(spki_der) {
        return p384::ecdsa::DerSignature::from_bytes(der_sig)
            .is_ok_and(|sig| k.verify_prehash(prehash, &sig).is_ok());
    }
    false
}

/// Returns the raw bytes of the first element inside a DER SEQUENCE (the TBS part of a
/// certificate), so signatures are checked over the exact bytes that were signed.
fn first_inner_tlv(der: &[u8]) -> Option<&[u8]> {
    fn header(b: &[u8]) -> Option<(usize, usize)> {
        let first_len = *b.get(1)?;
        if first_len < 0x80 {
            return Some((2, first_len as usize));
        }
        let n = (first_len & 0x7f) as usize;
        if n == 0 || n > 4 || b.len() < 2 + n {
            return None;
        }
        let len = b[2..2 + n]
            .iter()
            .fold(0usize, |a, &x| (a << 8) | x as usize);
        Some((2 + n, len))
    }
    if der.first() != Some(&0x30) {
        return None;
    }
    let (h, len) = header(der)?;
    let inner = der.get(h..h + len)?;
    let (ih, ilen) = header(inner)?;
    inner.get(..ih + ilen)
}

fn cert_time_ok(cert: &Certificate, t: UnixTime) -> bool {
    let v = cert.tbs_certificate().validity();
    let nb = v.not_before.to_unix_duration().as_secs() as i64;
    let na = v.not_after.to_unix_duration().as_secs() as i64;
    nb <= t && t <= na
}

fn spki_der(cert: &Certificate) -> Option<Vec<u8>> {
    cert.tbs_certificate()
        .subject_public_key_info()
        .to_der()
        .ok()
}

/// Checks that `issuer` signed `child_der`: the child's issuer name equals the issuer's
/// subject name and the issuer's key verifies the signature.
pub(crate) fn signed_by(child_der: &[u8], child: &Certificate, issuer: &Certificate) -> bool {
    let (Some(tbs), Some(key)) = (first_inner_tlv(child_der), spki_der(issuer)) else {
        return false;
    };
    let names_match = match (
        child.tbs_certificate().issuer().to_der(),
        issuer.tbs_certificate().subject().to_der(),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if !names_match {
        return false;
    }
    let oid = child.signature_algorithm().oid.to_string();
    let prehash: Vec<u8> = match oid.as_str() {
        OID_ECDSA_SHA256 => Sha256::digest(tbs).to_vec(),
        OID_ECDSA_SHA384 => Sha384::digest(tbs).to_vec(),
        _ => return false,
    };
    let Some(sig) = child.signature().as_bytes() else {
        return false;
    };
    verify_ecdsa(&key, &prehash, sig)
}

fn is_ca(cert: &Certificate) -> bool {
    matches!(cert.tbs_certificate().get_extension::<BasicConstraints>(), Ok(Some((_, bc))) if bc.ca)
}

/// Verifies that the leaf chains to a self-signed Fulcio CA in `anchors`, with every
/// certificate valid at `t`.
fn verify_chain(
    leaf_der: &[u8],
    leaf: &Certificate,
    anchors: &[Vec<u8>],
    t: UnixTime,
) -> Result<()> {
    let cas: Vec<(Vec<u8>, Certificate)> = anchors
        .iter()
        .filter_map(|d| Certificate::from_der(d).ok().map(|c| (d.clone(), c)))
        .collect();
    if !cert_time_ok(leaf, t) {
        return err(
            ErrorKind::Certificate,
            "signing certificate was not valid at the logged signing time",
        );
    }
    let mut current: (Vec<u8>, Certificate) = (leaf_der.to_vec(), leaf.clone());
    for _ in 0..MAX_CHAIN_DEPTH {
        let Some(next) = cas.iter().find(|(_, ca)| {
            is_ca(ca) && cert_time_ok(ca, t) && signed_by(&current.0, &current.1, ca)
        }) else {
            return err(
                ErrorKind::Certificate,
                "signing certificate does not chain to a trusted Fulcio CA",
            );
        };
        if signed_by(&next.0, &next.1, &next.1) {
            return Ok(());
        }
        current = next.clone();
    }
    err(ErrorKind::Certificate, "certificate chain is too long")
}

fn leaf_identity(leaf: &Certificate) -> Result<(String, IdentityKind, String)> {
    let tbs = leaf.tbs_certificate();
    match tbs.get_extension::<ExtendedKeyUsage>() {
        Ok(Some((_, eku))) if eku.0.iter().any(|o| o.to_string() == OID_CODE_SIGNING) => {}
        _ => {
            return err(
                ErrorKind::Certificate,
                "signing certificate lacks the code-signing usage",
            );
        }
    }
    let uris: Vec<(String, IdentityKind)> = match tbs.get_extension::<SubjectAltName>() {
        Ok(Some((_, san))) => san
            .0
            .iter()
            .filter_map(|g| match g {
                GeneralName::UniformResourceIdentifier(u) => {
                    Some((u.to_string(), IdentityKind::Uri))
                }
                GeneralName::Rfc822Name(e) => Some((e.to_string(), IdentityKind::Email)),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    // Workflow identities are URIs; people sign with an email identity. The kind is kept
    // so an authorization only ever matches identities of its own kind.
    let [(identity, kind)] = uris.as_slice() else {
        return err(
            ErrorKind::Certificate,
            "signing certificate must carry exactly one URI or email identity",
        );
    };
    let mut issuer = None;
    for ext in tbs.extensions().map(|e| e.as_slice()).unwrap_or(&[]) {
        let oid = ext.extn_id.to_string();
        let raw = ext.extn_value.as_bytes();
        if oid == OID_FULCIO_ISSUER_V2 {
            issuer = Utf8StringRef::from_der(raw)
                .ok()
                .map(|u| u.as_str().to_string());
            break;
        }
        if oid == OID_FULCIO_ISSUER_V1 {
            issuer = std::str::from_utf8(raw).ok().map(str::to_string);
        }
    }
    let Some(issuer) = issuer else {
        return err(
            ErrorKind::Certificate,
            "signing certificate has no OIDC issuer",
        );
    };
    Ok((identity.clone(), *kind, issuer))
}

fn leaf_hash(body: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update([0u8]);
    h.update(body);
    h.finalize().into()
}

fn node_hash(l: &[u8], r: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update([1u8]);
    h.update(l);
    h.update(r);
    h.finalize().into()
}

/// RFC 9162 §2.1.3.2 inclusion proof verification.
pub fn verify_inclusion(
    index: u64,
    size: u64,
    leaf: &[u8; 32],
    proof: &[Vec<u8>],
    root: &[u8],
) -> bool {
    if index >= size {
        return false;
    }
    let (mut fn_, mut sn) = (index, size - 1);
    let mut r = *leaf;
    for p in proof {
        if p.len() != 32 || sn == 0 {
            return false;
        }
        if fn_ & 1 == 1 || fn_ == sn {
            r = node_hash(p, &r);
            if fn_ & 1 == 0 {
                while fn_ & 1 == 0 && fn_ != 0 {
                    fn_ >>= 1;
                    sn >>= 1;
                }
            }
        } else {
            r = node_hash(&r, p);
        }
        fn_ >>= 1;
        sn >>= 1;
    }
    sn == 0 && r.as_slice() == root
}

/// The SET payload Rekor signs: canonical JSON of body, integrated time, log ID and index.
pub fn set_payload(body: &[u8], integrated_time: i64, log_id_hex: &str, log_index: u64) -> Vec<u8> {
    obj([
        ("body", s(crate::encoding::b64_encode(body))),
        ("integratedTime", int(integrated_time)),
        ("logID", s(log_id_hex)),
        ("logIndex", int(log_index)),
    ])
    .to_canonical()
    .into_bytes()
}

/// The key ID of a log: SHA-256 of its PKIX public key DER.
pub fn log_key_id(log: &RekorLog) -> [u8; 32] {
    Sha256::digest(&log.public_key_der).into()
}

/// Verifies a signed-note checkpoint and returns (tree size, root hash).
fn verify_checkpoint(envelope: &str, log: &RekorLog) -> Result<(u64, Vec<u8>)> {
    let Some((note, sigs)) = envelope.split_once("\n\n") else {
        return err(ErrorKind::Transparency, "malformed checkpoint");
    };
    let note_text = format!("{note}\n");
    let lines: Vec<&str> = note.split('\n').collect();
    if lines.len() < 3 || lines[0] != log.origin {
        return err(
            ErrorKind::Transparency,
            "checkpoint origin does not match the trusted log",
        );
    }
    let size = lines[1]
        .parse::<u64>()
        .ok()
        .filter(|n| n.to_string() == lines[1]);
    let root = b64_decode(lines[2]).ok().filter(|r| r.len() == 32);
    let (Some(size), Some(root)) = (size, root) else {
        return err(ErrorKind::Transparency, "malformed checkpoint body");
    };
    let key_name = log.origin.split(" - ").next().unwrap_or(&log.origin);
    let hint = &log_key_id(log)[..4];
    let prehash = Sha256::digest(note_text.as_bytes());
    let signed = sigs.lines().any(|line| {
        let Some(rest) = line.strip_prefix("\u{2014} ") else {
            return false;
        };
        let Some((name, b64)) = rest.rsplit_once(' ') else {
            return false;
        };
        let Ok(raw) = b64_decode(b64) else {
            return false;
        };
        (name == key_name || name == log.origin)
            && raw.len() > 4
            && &raw[..4] == hint
            && verify_ecdsa(&log.public_key_der, &prehash, &raw[4..])
    });
    if !signed {
        return err(
            ErrorKind::Transparency,
            "checkpoint is not signed by the trusted log key",
        );
    }
    Ok((size, root))
}

/// Checks that the hashedrekord body describes this artifact, signature and certificate.
fn check_body(
    body: &[u8],
    artifact_digest: &[u8],
    signature: &[u8],
    cert_der: &[u8],
) -> Result<()> {
    let v = json::parse(body)?;
    let f = Fields::new("rekor entry", &v)?;
    let spec = f.object("spec")?;
    let hash = spec.object("data")?.object("hash")?;
    let sig = spec.object("signature")?;
    let pem = b64_decode(sig.object("publicKey")?.str("content")?)?;
    let pem_der = pem_decode("CERTIFICATE", std::str::from_utf8(&pem).unwrap_or(""))?;
    let ok = f.str("kind")? == "hashedrekord"
        && f.str("apiVersion")? == "0.0.1"
        && hash.str("algorithm")? == "sha256"
        && hash.str("value")? == hex_encode(artifact_digest)
        && b64_decode(sig.str("content")?)? == signature
        && pem_der == cert_der;
    if ok {
        Ok(())
    } else {
        err(
            ErrorKind::Transparency,
            "transparency log entry does not match this signature",
        )
    }
}

fn verify_entry(e: &TlogEntry, logs: &[RekorLog]) -> Result<RekorLog> {
    let Some(log) = logs
        .iter()
        .find(|l| log_key_id(l).as_slice() == e.log_key_id.as_slice())
    else {
        return err(
            ErrorKind::Transparency,
            "log entry is from an untrusted transparency log",
        );
    };
    let payload = set_payload(
        &e.body,
        e.integrated_time,
        &hex_encode(&e.log_key_id),
        e.log_index,
    );
    if !verify_ecdsa(&log.public_key_der, &Sha256::digest(&payload), &e.set) {
        return err(
            ErrorKind::Transparency,
            "signed entry timestamp does not verify",
        );
    }
    let leaf = leaf_hash(&e.body);
    if !verify_inclusion(e.proof_index, e.tree_size, &leaf, &e.hashes, &e.root_hash) {
        return err(ErrorKind::Transparency, "inclusion proof does not verify");
    }
    let (size, root) = verify_checkpoint(&e.checkpoint, log)?;
    if size != e.tree_size || root != e.root_hash {
        return err(
            ErrorKind::Transparency,
            "checkpoint does not match the inclusion proof",
        );
    }
    Ok(log.clone())
}

/// Verifies a Sigstore bundle over `artifact` against the root's Sigstore trust material.
/// Publisher authorization is checked separately by the caller using the returned identity.
pub fn verify_bundle(
    bundle: &[u8],
    artifact: &[u8],
    trust: &SigstoreTrust,
) -> Result<SigstoreEvidence> {
    let b = parse_bundle(bundle)?;
    let digest = Sha256::digest(artifact);
    if b.digest != digest.as_slice() {
        return err(
            ErrorKind::Digest,
            "bundle digest does not match the release record",
        );
    }
    // Use the first entry from a trusted log; every check below must pass for it.
    let Some(entry) = b.tlog.iter().find(|e| {
        trust
            .rekor_logs
            .iter()
            .any(|l| log_key_id(l).as_slice() == e.log_key_id.as_slice())
    }) else {
        return err(
            ErrorKind::Transparency,
            "no log entry from a trusted transparency log",
        );
    };
    let log = verify_entry(entry, &trust.rekor_logs)?;
    check_body(&entry.body, &digest, &b.signature, &b.cert_der)?;
    let leaf = match Certificate::from_der(&b.cert_der) {
        Ok(c) => c,
        Err(e) => {
            return err(
                ErrorKind::Certificate,
                format!("invalid signing certificate: {e}"),
            );
        }
    };
    let t = entry.integrated_time;
    verify_chain(&b.cert_der, &leaf, &trust.fulcio_certs, t)?;
    let (identity, identity_kind, issuer) = leaf_identity(&leaf)?;
    if !trust.oidc_issuers.contains(&issuer) {
        return err(
            ErrorKind::Certificate,
            format!("OIDC issuer `{issuer}` is not trusted"),
        );
    }
    let Some(key) = spki_der(&leaf) else {
        return err(ErrorKind::Certificate, "invalid signing key");
    };
    if !verify_ecdsa(&key, &digest, &b.signature) {
        return err(
            ErrorKind::Signature,
            "release record signature does not verify",
        );
    }
    Ok(SigstoreEvidence {
        identity,
        identity_kind,
        issuer,
        signed_at: t,
        log_index: entry.log_index,
        log_origin: log.origin,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree_root(leaves: &[[u8; 32]]) -> [u8; 32] {
        if leaves.len() == 1 {
            return leaves[0];
        }
        let k = leaves.len().next_power_of_two() / 2;
        node_hash(&tree_root(&leaves[..k]), &tree_root(&leaves[k..]))
    }

    fn path(index: usize, leaves: &[[u8; 32]]) -> Vec<Vec<u8>> {
        if leaves.len() == 1 {
            return vec![];
        }
        let k = leaves.len().next_power_of_two() / 2;
        if index < k {
            let mut p = path(index, &leaves[..k]);
            p.push(tree_root(&leaves[k..]).to_vec());
            p
        } else {
            let mut p = path(index - k, &leaves[k..]);
            p.push(tree_root(&leaves[..k]).to_vec());
            p
        }
    }

    #[test]
    fn inclusion_proofs_for_all_shapes() {
        for n in 1..=9usize {
            let leaves: Vec<[u8; 32]> = (0..n).map(|i| leaf_hash(&[i as u8])).collect();
            let root = tree_root(&leaves);
            for i in 0..n {
                let p = path(i, &leaves);
                assert!(
                    verify_inclusion(i as u64, n as u64, &leaves[i], &p, &root),
                    "n={n} i={i}"
                );
                let other = leaf_hash(b"x");
                assert!(!verify_inclusion(i as u64, n as u64, &other, &p, &root));
            }
            assert!(!verify_inclusion(
                n as u64,
                n as u64,
                &leaves[0],
                &[],
                &root
            ));
        }
    }

    #[test]
    fn der_helpers() {
        assert!(first_inner_tlv(&[0x31, 0]).is_none());
        assert_eq!(
            first_inner_tlv(&[0x30, 3, 0x02, 1, 5]),
            Some(&[0x02, 1, 5][..])
        );
        assert!(first_inner_tlv(&[0x30, 0x80]).is_none());
        assert!(!verify_ecdsa(b"junk", &[0; 32], b"sig"));
        assert_eq!(
            set_payload(b"x", 5, "ab", 7),
            br#"{"body":"eA==","integratedTime":5,"logID":"ab","logIndex":7}"#
        );
    }

    #[test]
    fn rejects_malformed_bundles() {
        let trust = SigstoreTrust {
            fulcio_certs: vec![],
            rekor_logs: vec![],
            oidc_issuers: vec![],
        };
        let e = verify_bundle(b"{\"mediaType\":\"x\"}", b"a", &trust).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Unsupported);
        assert!(verify_bundle(b"not json", b"a", &trust).is_err());
    }
}
