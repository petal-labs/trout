//! Deterministic fixture builder for registry tests and the example feed.
//!
//! Enabled by the `testkit` feature. Builds a fixture trust root (Ed25519 root and index
//! keys, a P-384 Fulcio-style CA, a P-256 Rekor-style log), Sigstore bundles and a
//! complete static feed. All keys come from fixed seeds and ECDSA uses RFC 6979, so the
//! output is byte-for-byte reproducible.

use crate::client::blob_rel_path;
use crate::encoding::{UnixTime, b64_encode, hex_encode, parse_time, pem_encode};
use crate::json::{Value, int, obj, s};
use crate::model::{
    Authorization, Blob, Dependency, IdentityKind, IndexDoc, KeySet, ProofCounts, RegistryDoc,
    RekorLog, ReleaseRecord, Revocation, RootDoc, SigstoreTrust, VersionEntry,
};
use crate::name::PackageName;
use crate::root::root_path;
use crate::sig::{SigEntry, SigFile, key_id};
use crate::sigstore::{BUNDLE_MEDIA_TYPE, OID_CODE_SIGNING, OID_FULCIO_ISSUER_V2, set_payload};
use ed25519_dalek::{Signer as _, SigningKey as EdKey};
use p256::pkcs8::EncodePublicKey;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;

pub const REGISTRY_ID: &str = "trout:fixture";
pub const ISSUER: &str = "https://token.actions.githubusercontent.com";
pub const LOG_ORIGIN: &str = "rekor.fixture.trout.dev - 4242";

pub fn t(text: &str) -> UnixTime {
    parse_time(text).expect("fixture time")
}

/// The fixed "now" used by fixture tests.
pub fn fixture_now() -> UnixTime {
    t("2026-12-22T00:00:00Z")
}

pub fn workflow_identity(repo: &str, tag: &str) -> String {
    format!("https://github.com/{repo}/.github/workflows/publish.yml@refs/tags/{tag}")
}

// ---------------------------------------------------------------------------
// Minimal DER writer (test certificates only)
// ---------------------------------------------------------------------------

pub mod der {
    pub fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        let n = content.len();
        if n < 0x80 {
            out.push(n as u8);
        } else {
            let bytes: Vec<u8> = n
                .to_be_bytes()
                .iter()
                .copied()
                .skip_while(|&b| b == 0)
                .collect();
            out.push(0x80 | bytes.len() as u8);
            out.extend(bytes);
        }
        out.extend_from_slice(content);
        out
    }

    pub fn seq(parts: &[Vec<u8>]) -> Vec<u8> {
        tlv(0x30, &parts.concat())
    }

    pub fn set(parts: &[Vec<u8>]) -> Vec<u8> {
        tlv(0x31, &parts.concat())
    }

    pub fn oid(dotted: &str) -> Vec<u8> {
        let arcs: Vec<u64> = dotted
            .split('.')
            .map(|a| a.parse().expect("oid arc"))
            .collect();
        let mut body = vec![(arcs[0] * 40 + arcs[1]) as u8];
        for &a in &arcs[2..] {
            let mut stack = vec![(a & 0x7f) as u8];
            let mut v = a >> 7;
            while v > 0 {
                stack.push(0x80 | (v & 0x7f) as u8);
                v >>= 7;
            }
            stack.reverse();
            body.extend(stack);
        }
        tlv(0x06, &body)
    }

    pub fn uint(v: u64) -> Vec<u8> {
        let mut b: Vec<u8> = v
            .to_be_bytes()
            .iter()
            .copied()
            .skip_while(|&x| x == 0)
            .collect();
        if b.is_empty() || b[0] & 0x80 != 0 {
            b.insert(0, 0);
        }
        tlv(0x02, &b)
    }

    pub fn utf8(s: &str) -> Vec<u8> {
        tlv(0x0c, s.as_bytes())
    }

    pub fn boolean(b: bool) -> Vec<u8> {
        tlv(0x01, &[if b { 0xff } else { 0 }])
    }

    pub fn octets(b: &[u8]) -> Vec<u8> {
        tlv(0x04, b)
    }

    pub fn bits(b: &[u8]) -> Vec<u8> {
        let mut c = vec![0u8];
        c.extend_from_slice(b);
        tlv(0x03, &c)
    }

    /// UTCTime before 2050, GeneralizedTime from 2050 on (RFC 5280).
    pub fn time(unix: i64) -> Vec<u8> {
        let iso = crate::encoding::format_time(unix);
        let digits: String = iso.chars().filter(|c| c.is_ascii_digit()).collect();
        let year: i64 = iso[..4].parse().expect("year");
        if year < 2050 {
            tlv(0x17, format!("{}Z", &digits[2..]).as_bytes())
        } else {
            tlv(0x18, format!("{digits}Z").as_bytes())
        }
    }

    pub fn ctx_explicit(n: u8, content: &[u8]) -> Vec<u8> {
        tlv(0xa0 | n, content)
    }
}

// ---------------------------------------------------------------------------
// Keys and certificates
// ---------------------------------------------------------------------------

pub fn ed_key(seed: u8) -> EdKey {
    EdKey::from_bytes(&[seed; 32])
}

pub fn ed_pub(k: &EdKey) -> [u8; 32] {
    k.verifying_key().to_bytes()
}

pub fn p256_key(seed: u8) -> p256::ecdsa::SigningKey {
    p256::ecdsa::SigningKey::from_slice(&[seed; 32]).expect("p256 key")
}

pub fn p384_key(seed: u8) -> p384::ecdsa::SigningKey {
    p384::ecdsa::SigningKey::from_slice(&[seed; 48]).expect("p384 key")
}

pub fn p256_spki(k: &p256::ecdsa::SigningKey) -> Vec<u8> {
    k.verifying_key()
        .to_public_key_der()
        .expect("spki")
        .as_bytes()
        .to_vec()
}

pub fn p384_spki(k: &p384::ecdsa::SigningKey) -> Vec<u8> {
    k.verifying_key()
        .to_public_key_der()
        .expect("spki")
        .as_bytes()
        .to_vec()
}

pub fn sign_p256(k: &p256::ecdsa::SigningKey, msg: &[u8]) -> Vec<u8> {
    let sig: p256::ecdsa::Signature = k.sign(msg);
    sig.to_der().as_bytes().to_vec()
}

pub fn sign_p384(k: &p384::ecdsa::SigningKey, msg: &[u8]) -> Vec<u8> {
    let sig: p384::ecdsa::Signature = k.sign(msg);
    sig.to_der().as_bytes().to_vec()
}

fn dn(cn: &str) -> Vec<u8> {
    der::seq(&[der::set(&[der::seq(&[der::oid("2.5.4.3"), der::utf8(cn)])])])
}

fn ext(oid: &str, critical: bool, value: &[u8]) -> Vec<u8> {
    let mut parts = vec![der::oid(oid)];
    if critical {
        parts.push(der::boolean(true));
    }
    parts.push(der::octets(value));
    der::seq(&parts)
}

/// Options for issuing a certificate.
#[derive(Clone)]
pub struct CertSpec {
    pub serial: u64,
    pub subject: String,
    pub issuer_name: String,
    pub not_before: UnixTime,
    pub not_after: UnixTime,
    pub spki: Vec<u8>,
    pub is_ca: bool,
    pub san_uri: Option<String>,
    /// Encode the SAN as an email address (rfc822Name) instead of a URI.
    pub san_is_email: bool,
    pub oidc_issuer: Option<String>,
    pub code_signing: bool,
}

/// Issues a certificate signed with ECDSA P-384/SHA-384 by `issuer_key`.
pub fn issue_cert(spec: &CertSpec, issuer_key: &p384::ecdsa::SigningKey) -> Vec<u8> {
    let alg = der::seq(&[der::oid("1.2.840.10045.4.3.3")]);
    let mut exts = Vec::new();
    if spec.is_ca {
        exts.push(ext("2.5.29.19", true, &der::seq(&[der::boolean(true)])));
    }
    if spec.code_signing {
        exts.push(ext(
            "2.5.29.37",
            false,
            &der::seq(&[der::oid(OID_CODE_SIGNING)]),
        ));
    }
    if let Some(uri) = &spec.san_uri {
        exts.push(ext(
            "2.5.29.17",
            true,
            &der::seq(&[der::tlv(
                if spec.san_is_email { 0x81 } else { 0x86 },
                uri.as_bytes(),
            )]),
        ));
    }
    if let Some(iss) = &spec.oidc_issuer {
        exts.push(ext(OID_FULCIO_ISSUER_V2, false, &der::utf8(iss)));
    }
    let mut tbs_parts = vec![
        der::ctx_explicit(0, &der::uint(2)),
        der::uint(spec.serial),
        alg.clone(),
        dn(&spec.issuer_name),
        der::seq(&[der::time(spec.not_before), der::time(spec.not_after)]),
        dn(&spec.subject),
        spec.spki.clone(),
    ];
    if !exts.is_empty() {
        tbs_parts.push(der::ctx_explicit(3, &der::seq(&exts)));
    }
    let tbs = der::seq(&tbs_parts);
    let sig = sign_p384(issuer_key, &tbs);
    der::seq(&[tbs, alg, der::bits(&sig)])
}

// ---------------------------------------------------------------------------
// Transparency log
// ---------------------------------------------------------------------------

fn leaf_hash(body: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update([0u8]);
    h.update(body);
    h.finalize().into()
}

fn node(l: &[u8], r: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update([1u8]);
    h.update(l);
    h.update(r);
    h.finalize().into()
}

fn mth(leaves: &[[u8; 32]]) -> [u8; 32] {
    if leaves.len() == 1 {
        return leaves[0];
    }
    let k = leaves.len().next_power_of_two() / 2;
    node(&mth(&leaves[..k]), &mth(&leaves[k..]))
}

fn audit_path(i: usize, leaves: &[[u8; 32]]) -> Vec<Vec<u8>> {
    if leaves.len() == 1 {
        return vec![];
    }
    let k = leaves.len().next_power_of_two() / 2;
    if i < k {
        let mut p = audit_path(i, &leaves[..k]);
        p.push(mth(&leaves[k..]).to_vec());
        p
    } else {
        let mut p = audit_path(i - k, &leaves[k..]);
        p.push(mth(&leaves[..k]).to_vec());
        p
    }
}

/// A Rekor-like append-only log with deterministic filler entries.
pub struct FixtureLog {
    pub key: p256::ecdsa::SigningKey,
    pub origin: String,
    pub leaves: Vec<[u8; 32]>,
}

impl FixtureLog {
    pub fn new(seed: u8, origin: &str) -> Self {
        let leaves = (0..3u8).map(|i| leaf_hash(&[b'f', i])).collect();
        Self {
            key: p256_key(seed),
            origin: origin.to_string(),
            leaves,
        }
    }

    pub fn trusted(&self) -> RekorLog {
        RekorLog {
            origin: self.origin.clone(),
            public_key_der: p256_spki(&self.key),
        }
    }

    pub fn key_id(&self) -> [u8; 32] {
        Sha256::digest(p256_spki(&self.key)).into()
    }

    pub fn checkpoint(&self, size: usize, root: &[u8], signer: &p256::ecdsa::SigningKey) -> String {
        let note = format!("{}\n{size}\n{}\n", self.origin, b64_encode(root));
        let name = self.origin.split(" - ").next().unwrap_or(&self.origin);
        let mut sig = self.key_id()[..4].to_vec();
        sig.extend(sign_p256(signer, note.as_bytes()));
        format!("{note}\n\u{2014} {name} {}\n", b64_encode(&sig))
    }
}

// ---------------------------------------------------------------------------
// Bundles
// ---------------------------------------------------------------------------

/// Knobs for producing valid and deliberately invalid bundles.
#[derive(Clone)]
pub struct BundleSpec {
    pub identity: String,
    pub issuer: String,
    pub signed_at: UnixTime,
    pub omit_inclusion_proof: bool,
    pub omit_set: bool,
    pub checkpoint_signer_seed: Option<u8>,
    pub set_signer_seed: Option<u8>,
    pub tamper_proof: bool,
    pub leaf_ca_seed: Option<u8>,
    pub code_signing: bool,
    /// Sign as a person (email SAN) rather than a workflow (URI SAN).
    pub email_identity: bool,
}

impl BundleSpec {
    pub fn new(identity: &str, signed_at: UnixTime) -> Self {
        Self {
            identity: identity.to_string(),
            issuer: ISSUER.to_string(),
            signed_at,
            omit_inclusion_proof: false,
            omit_set: false,
            checkpoint_signer_seed: None,
            set_signer_seed: None,
            tamper_proof: false,
            leaf_ca_seed: None,
            code_signing: true,
            email_identity: false,
        }
    }
}

// ---------------------------------------------------------------------------
// Fixture registry
// ---------------------------------------------------------------------------

/// A complete fixture registry: keys, root, and an in-memory static feed.
pub struct Fixture {
    pub registry_id: String,
    pub root_keys: Vec<EdKey>,
    pub index_key: EdKey,
    pub ca_key: p384::ecdsa::SigningKey,
    pub ca_cert: Vec<u8>,
    pub log: FixtureLog,
    pub root: RootDoc,
    pub registry_generation: u64,
    pub index_generations: BTreeMap<String, u64>,
    pub versions: BTreeMap<String, Vec<VersionEntry>>,
    /// Index-signed owners per package (the root names none by default).
    pub owners: BTreeMap<String, Vec<Authorization>>,
    pub files: BTreeMap<String, Vec<u8>>,
    serial: u64,
}

pub fn sign_doc(bytes: &[u8], keys: &[&EdKey]) -> Vec<u8> {
    SigFile {
        signatures: keys
            .iter()
            .map(|k| SigEntry {
                keyid: key_id(&ed_pub(k)),
                sig: k.sign(bytes).to_bytes(),
            })
            .collect(),
    }
    .to_bytes()
}

impl Default for Fixture {
    fn default() -> Self {
        Self::new()
    }
}

impl Fixture {
    pub fn new() -> Self {
        let root_keys = vec![ed_key(1), ed_key(2)];
        let index_key = ed_key(10);
        let ca_key = p384_key(20);
        let ca_cert = issue_cert(
            &CertSpec {
                serial: 1,
                subject: "trout fixture fulcio".into(),
                issuer_name: "trout fixture fulcio".into(),
                not_before: t("2025-01-01T00:00:00Z"),
                not_after: t("2036-01-01T00:00:00Z"),
                spki: p384_spki(&ca_key),
                is_ca: true,
                san_uri: None,
                san_is_email: false,
                oidc_issuer: None,
                code_signing: false,
            },
            &ca_key,
        );
        let log = FixtureLog::new(30, LOG_ORIGIN);
        let mut owners = BTreeMap::new();
        for (name, repo) in [
            ("trout-http", "petal-labs/trout-http"),
            ("trout-json-extra", "petal-labs/trout-json-extra"),
        ] {
            owners.insert(
                name.to_string(),
                vec![Authorization {
                    kind: IdentityKind::Uri,
                    identity: workflow_identity(repo, "v*"),
                    issuer: ISSUER.into(),
                    not_before: t("2026-01-01T00:00:00Z"),
                    not_after: None,
                }],
            );
        }
        let root = RootDoc {
            registry_id: REGISTRY_ID.into(),
            version: 1,
            expires: t("2027-12-31T00:00:00Z"),
            root_keys: KeySet {
                threshold: 2,
                keys: root_keys.iter().map(ed_pub).collect(),
            },
            index_keys: KeySet {
                threshold: 1,
                keys: vec![ed_pub(&index_key)],
            },
            sigstore: SigstoreTrust {
                fulcio_certs: vec![ca_cert.clone()],
                rekor_logs: vec![log.trusted()],
                oidc_issuers: vec![ISSUER.into()],
            },
            owners: BTreeMap::new(),
            reserved: vec!["trout-internal".into()],
            revoked: vec![],
        };
        let mut f = Self {
            registry_id: REGISTRY_ID.into(),
            root_keys,
            index_key,
            ca_key,
            ca_cert,
            log,
            root,
            registry_generation: 0,
            index_generations: BTreeMap::new(),
            versions: BTreeMap::new(),
            owners,
            files: BTreeMap::new(),
            serial: 100,
        };
        f.write_root();
        f.write_registry(BTreeMap::new());
        f
    }

    pub fn root_bytes(&self, version: u64) -> (Vec<u8>, Vec<u8>) {
        let p = root_path(version);
        (
            self.files[&p].clone(),
            self.files[&format!("{p}.sig")].clone(),
        )
    }

    /// Writes the current root as `root/<version>.root.json`, signed by `self.root_keys`
    /// (and by `extra_signers`, used for rotation).
    pub fn write_root_signed(&mut self, extra_signers: &[EdKey]) {
        let bytes = self.root.to_bytes();
        let mut signers: Vec<&EdKey> = self.root_keys.iter().collect();
        signers.extend(extra_signers.iter());
        let sig = sign_doc(&bytes, &signers);
        let p = root_path(self.root.version);
        self.files.insert(p.clone(), bytes);
        self.files.insert(format!("{p}.sig"), sig);
    }

    pub fn write_root(&mut self) {
        self.write_root_signed(&[]);
    }

    pub fn write_registry(&mut self, blob_routes: BTreeMap<String, String>) {
        self.registry_generation += 1;
        let doc = RegistryDoc {
            registry_id: self.registry_id.clone(),
            generation: self.registry_generation,
            expires: t("2027-01-31T00:00:00Z"),
            protocol: 1,
            root_version: self.root.version,
            blob_routes,
        };
        let bytes = doc.to_bytes();
        self.files.insert(
            "registry.json.sig".into(),
            sign_doc(&bytes, &[&self.index_key]),
        );
        self.files.insert("registry.json".into(), bytes);
    }

    pub fn write_index(&mut self, name: &str, expires: UnixTime) {
        let generation = {
            let g = self.index_generations.entry(name.to_string()).or_insert(0);
            *g += 1;
            *g
        };
        let doc = IndexDoc {
            registry_id: self.registry_id.clone(),
            name: name.to_string(),
            generation,
            expires,
            owners: self.owners.get(name).cloned().unwrap_or_default(),
            versions: self.versions.get(name).cloned().unwrap_or_default(),
        };
        let path = PackageName::parse(name).expect("name").index_path();
        let bytes = doc.to_bytes();
        self.files
            .insert(format!("{path}.sig"), sign_doc(&bytes, &[&self.index_key]));
        self.files.insert(path, bytes);
    }

    /// Replaces a package's index-signed owners and writes a new version list generation.
    pub fn set_owners(&mut self, name: &str, owners: Vec<Authorization>) {
        self.owners.insert(name.to_string(), owners);
        self.write_index(name, t("2027-01-31T00:00:00Z"));
    }

    /// A release record for a synthetic archive.
    pub fn record(
        &self,
        name: &str,
        version: &str,
        deps: &[(&str, &str)],
        archive: &[u8],
    ) -> ReleaseRecord {
        let ffi = name == "trout-sqlite-sys";
        ReleaseRecord {
            registry_id: self.registry_id.clone(),
            name: name.into(),
            version: version.into(),
            dependencies: deps
                .iter()
                .map(|(n, r)| Dependency {
                    registry_id: self.registry_id.clone(),
                    name: n.to_string(),
                    req: r.to_string(),
                })
                .collect(),
            archive: Blob {
                sha256: hex_encode(&Sha256::digest(archive)),
                size: archive.len() as u64,
            },
            source_tree_hash: format!(
                "sha256:{}",
                hex_encode(&Sha256::digest([archive, b"tree"].concat()))
            ),
            spec_closure_hash: format!(
                "sha256:{}",
                hex_encode(&Sha256::digest([archive, b"spec"].concat()))
            ),
            proof_manifest: None,
            toolchain: "trout 0.3.0".into(),
            verifier_profile: "trout-verify-v0.3".into(),
            effects: if ffi {
                vec!["FFI".into()]
            } else {
                vec!["Async".into(), "Net".into()]
            },
            ffi: if ffi { vec!["sqlite3".into()] } else { vec![] },
            unverified: vec![],
            proof_counts: ProofCounts {
                obligations: 142,
                proved: 142,
                trusted_exemptions: 0,
            },
        }
    }

    /// Builds a Sigstore bundle over `artifact` and appends its entry to the log.
    pub fn bundle(&mut self, artifact: &[u8], spec: &BundleSpec) -> Vec<u8> {
        self.serial += 1;
        let leaf_key = p256_key((self.serial % 200) as u8 + 40);
        let ca_key = spec
            .leaf_ca_seed
            .map(p384_key)
            .unwrap_or_else(|| self.ca_key.clone());
        let cert = issue_cert(
            &CertSpec {
                serial: self.serial,
                subject: String::new(),
                issuer_name: "trout fixture fulcio".into(),
                not_before: spec.signed_at - 60,
                not_after: spec.signed_at + 540,
                spki: p256_spki(&leaf_key),
                is_ca: false,
                san_uri: Some(spec.identity.clone()),
                san_is_email: spec.email_identity,
                oidc_issuer: Some(spec.issuer.clone()),
                code_signing: spec.code_signing,
            },
            &ca_key,
        );
        let digest = Sha256::digest(artifact);
        let signature = sign_p256(&leaf_key, artifact);
        let body = obj([
            ("apiVersion", s("0.0.1")),
            ("kind", s("hashedrekord")),
            (
                "spec",
                obj([
                    (
                        "data",
                        obj([(
                            "hash",
                            obj([
                                ("algorithm", s("sha256")),
                                ("value", s(hex_encode(&digest))),
                            ]),
                        )]),
                    ),
                    (
                        "signature",
                        obj([
                            ("content", s(b64_encode(&signature))),
                            (
                                "publicKey",
                                obj([(
                                    "content",
                                    s(b64_encode(pem_encode("CERTIFICATE", &cert).as_bytes())),
                                )]),
                            ),
                        ]),
                    ),
                ]),
            ),
        ])
        .to_canonical()
        .into_bytes();
        self.log.leaves.push(leaf_hash(&body));
        let index = self.log.leaves.len() - 1;
        let size = self.log.leaves.len();
        let root = mth(&self.log.leaves);
        let mut hashes = audit_path(index, &self.log.leaves);
        if spec.tamper_proof && !hashes.is_empty() {
            hashes[0][0] ^= 1;
        }
        let ckpt_signer = spec
            .checkpoint_signer_seed
            .map(p256_key)
            .unwrap_or_else(|| self.log.key.clone());
        let checkpoint = self.log.checkpoint(size, &root, &ckpt_signer);
        let log_id = self.log.key_id();
        let set_signer = spec
            .set_signer_seed
            .map(p256_key)
            .unwrap_or_else(|| self.log.key.clone());
        let set = sign_p256(
            &set_signer,
            &set_payload(&body, spec.signed_at, &hex_encode(&log_id), index as u64),
        );
        let mut entry = BTreeMap::new();
        entry.insert("logIndex".to_string(), s(index.to_string()));
        entry.insert(
            "logId".to_string(),
            obj([("keyId", s(b64_encode(&log_id)))]),
        );
        entry.insert(
            "kindVersion".to_string(),
            obj([("kind", s("hashedrekord")), ("version", s("0.0.1"))]),
        );
        entry.insert("integratedTime".to_string(), s(spec.signed_at.to_string()));
        entry.insert("canonicalizedBody".to_string(), s(b64_encode(&body)));
        if !spec.omit_set {
            entry.insert(
                "inclusionPromise".to_string(),
                obj([("signedEntryTimestamp", s(b64_encode(&set)))]),
            );
        }
        if !spec.omit_inclusion_proof {
            entry.insert(
                "inclusionProof".to_string(),
                obj([
                    ("logIndex", s(index.to_string())),
                    ("rootHash", s(b64_encode(&root))),
                    ("treeSize", s(size.to_string())),
                    (
                        "hashes",
                        Value::Array(hashes.iter().map(|h| s(b64_encode(h))).collect()),
                    ),
                    ("checkpoint", obj([("envelope", s(checkpoint))])),
                ]),
            );
        }
        let bundle = obj([
            ("mediaType", s(BUNDLE_MEDIA_TYPE)),
            (
                "verificationMaterial",
                obj([
                    ("certificate", obj([("rawBytes", s(b64_encode(&cert)))])),
                    ("tlogEntries", Value::Array(vec![Value::Object(entry)])),
                ]),
            ),
            (
                "messageSignature",
                obj([
                    (
                        "messageDigest",
                        obj([
                            ("algorithm", s("SHA2_256")),
                            ("digest", s(b64_encode(&digest))),
                        ]),
                    ),
                    ("signature", s(b64_encode(&signature))),
                ]),
            ),
        ]);
        bundle.to_document_bytes()
    }

    /// Signs a release record file as a publish workflow's sign job would: a Sigstore
    /// bundle over `record_bytes` from the fixture Fulcio CA and log, for `identity`
    /// (a workflow SAN URI), logged at the current system time. The time is the real
    /// clock's because `trout registry` admits against it, and a claim registered
    /// earlier by `register-check` must precede the signature.
    pub fn sign_record_file(&mut self, record_bytes: &[u8], identity: &str) -> Vec<u8> {
        use crate::encoding::{Clock as _, SystemClock};
        self.bundle(record_bytes, &BundleSpec::new(identity, SystemClock.now()))
    }

    /// Publishes a release: archive blob, record, bundle and an updated version list.
    pub fn publish_with(
        &mut self,
        record: ReleaseRecord,
        archive: &[u8],
        spec: &BundleSpec,
    ) -> String {
        let name = PackageName::parse(&record.name).expect("name");
        let bytes = record.to_bytes();
        let sha = hex_encode(&Sha256::digest(&bytes));
        let bundle = self.bundle(&bytes, spec);
        self.files.insert(
            format!("blobs/{}", blob_rel_path(&record.archive.sha256)),
            archive.to_vec(),
        );
        self.files.insert(name.release_path(&record.version), bytes);
        self.files.insert(name.bundle_path(&record.version), bundle);
        self.versions
            .entry(record.name.clone())
            .or_default()
            .push(VersionEntry {
                version: record.version.clone(),
                record_sha256: sha.clone(),
                yanked: false,
                yank_reason: None,
            });
        self.write_index(&record.name, t("2027-01-31T00:00:00Z"));
        sha
    }

    pub fn publish(
        &mut self,
        name: &str,
        version: &str,
        deps: &[(&str, &str)],
        repo: &str,
    ) -> String {
        let archive = format!("{name}-{version} archive bytes").into_bytes();
        let record = self.record(name, version, deps, &archive);
        let spec = BundleSpec::new(
            &workflow_identity(repo, &format!("v{version}")),
            t("2026-06-01T12:00:00Z"),
        );
        self.publish_with(record, &archive, &spec)
    }

    pub fn yank(&mut self, name: &str, version: &str, reason: Option<&str>, yanked: bool) {
        if let Some(e) = self
            .versions
            .get_mut(name)
            .and_then(|v| v.iter_mut().find(|e| e.version == version))
        {
            e.yanked = yanked;
            e.yank_reason = if yanked {
                reason.map(str::to_string)
            } else {
                None
            };
        }
        self.write_index(name, t("2027-01-31T00:00:00Z"));
    }

    /// Publishes root version N+1 with `mutate` applied, signed by old and new root keys.
    pub fn rotate_root(
        &mut self,
        new_root_keys: Option<Vec<EdKey>>,
        mutate: impl FnOnce(&mut RootDoc),
    ) {
        let old_keys = self.root_keys.clone();
        self.root.version += 1;
        if let Some(keys) = new_root_keys {
            self.root.root_keys = KeySet {
                threshold: keys.len() as u64,
                keys: keys.iter().map(ed_pub).collect(),
            };
            self.root_keys = keys;
        }
        mutate(&mut self.root);
        self.write_root_signed(&old_keys);
    }

    pub fn revoke(&mut self, name: &str, version: &str, record_sha256: &str, reason: &str) {
        self.rotate_root(None, |r| {
            r.revoked.push(Revocation {
                name: name.into(),
                version: version.into(),
                record_sha256: record_sha256.into(),
                reason: reason.into(),
            })
        });
    }

    pub fn write_to(&self, dir: &Path) -> std::io::Result<()> {
        for (path, bytes) in &self.files {
            let p = dir.join(path);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(p, bytes)?;
        }
        Ok(())
    }

    /// The standard example feed: `trout-http` 0.2.0 and 0.3.0 (0.3.0 depends on
    /// `trout-json-extra`), `trout-json-extra` 1.0.0, with 0.2.0 yanked. Both packages'
    /// owners are on their index documents; the root names no owners.
    pub fn example() -> Self {
        let mut f = Self::new();
        f.publish(
            "trout-json-extra",
            "1.0.0",
            &[],
            "petal-labs/trout-json-extra",
        );
        f.publish("trout-http", "0.2.0", &[], "petal-labs/trout-http");
        f.publish(
            "trout-http",
            "0.3.0",
            &[("trout-json-extra", "^1.0.0")],
            "petal-labs/trout-http",
        );
        f.yank("trout-http", "0.2.0", Some("superseded by 0.3.0"), true);
        f
    }
}

/// JSON value helper re-exported for tests that build documents by hand.
pub fn doc(fields: BTreeMap<String, Value>) -> Vec<u8> {
    Value::Object(fields).to_document_bytes()
}

pub fn integer(v: i64) -> Value {
    int(v)
}
