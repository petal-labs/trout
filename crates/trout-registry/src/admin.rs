//! Operator tooling: Ed25519 key files, root documents built from a policy, detached
//! root signatures and root chain checks (`trout registry keygen | root ...`).
//!
//! A private key is stored as one line, `trout-ed25519-seed:<base64 of the 32-byte seed>`,
//! in a file only its owner can read, or in an environment variable in CI. Private keys
//! never appear in arguments, output or error messages.

use crate::encoding::{Clock, SystemClock, UnixTime, b64_decode, b64_encode, parse_time};
use crate::error::{ErrorKind, RegistryError, Result, err};
use crate::intake::GITHUB_ISSUER;
use crate::json::{Value, int, obj, s};
use crate::model::{FORMAT_V1, Fields, RekorLog, RootDoc, SigstoreTrust, TYPE_ROOT};
use crate::root::{verify_anchor, verify_successor};
use crate::sig::{SigEntry, SigFile, key_id};
use crate::sigstore::{log_key_id, signed_by};
use ed25519_dalek::{Signer as _, SigningKey};
use p256::pkcs8::DecodePublicKey as _;
use std::io::{Read as _, Write as _};
use std::path::Path;
use x509_cert::der::Decode as _;

/// The prefix of a private key file line or key variable.
pub const SEED_PREFIX: &str = "trout-ed25519-seed:";
/// The `baseUrl` of the Rekor v1 production log in a Sigstore trusted root.
pub const REKOR_V1_URL: &str = "https://rekor.sigstore.dev";

/// The largest key file accepted (a key line is 64 bytes).
pub const MAX_KEY_FILE_BYTES: u64 = 256;

/// The fields of a root policy: the root document fields except `type` and `format`.
const POLICY_FIELDS: [&str; 9] = [
    "registry_id",
    "version",
    "expires",
    "root_keys",
    "index_keys",
    "sigstore",
    "owners",
    "reserved",
    "revoked",
];

fn key_err(message: String) -> RegistryError {
    RegistryError::new(ErrorKind::Key, message)
}

// ---------------------------------------------------------------------------
// Key files
// ---------------------------------------------------------------------------

/// Generates an Ed25519 key using the OS random source and writes its seed to a new file at
/// `path` (never overwriting one) with mode 0600 on Unix. On Windows,
/// use a private directory as the file inherits its ACL. Returns the raw public key.
pub fn generate_key_file(path: &Path) -> Result<[u8; 32]> {
    let shown = path.display();
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed)
        .map_err(|e| key_err(format!("cannot obtain random bytes from the OS: {e}")))?;
    let public = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
    let mut line = SEED_PREFIX.as_bytes().to_vec();
    line.extend_from_slice(b64_encode(&seed).as_bytes());
    line.push(b'\n');
    seed.fill(0);

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let written = match opts.open(path) {
        Ok(mut file) => match file.write_all(&line).and_then(|()| file.sync_all()) {
            Ok(()) => Ok(()),
            Err(e) => {
                drop(file);
                let _ = std::fs::remove_file(path);
                Err(key_err(format!("cannot write key file `{shown}`: {e}")))
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(key_err(format!(
            "`{shown}` already exists; refusing to overwrite a key file"
        ))),
        Err(e) => Err(key_err(format!("cannot create key file `{shown}`: {e}"))),
    };
    line.fill(0);
    written.map(|()| public)
}

/// Loads a private key file written by [`generate_key_file`]. On Unix, a file that grants
/// any permission to its group or to others is refused.
pub fn load_signing_key(path: &Path) -> Result<SigningKey> {
    let shown = path.display();
    let io = |e: std::io::Error| key_err(format!("cannot read key file `{shown}`: {e}"));
    // Check and read through one handle, so the checked file is the one that is read.
    let mut file = std::fs::File::open(path).map_err(|e| {
        // Windows refuses ordinary file opens on directories before metadata is available.
        if path.is_dir() {
            key_err(format!("key file `{shown}` is not a regular file"))
        } else {
            io(e)
        }
    })?;
    let meta = file.metadata().map_err(io)?;
    if !meta.is_file() {
        return Err(key_err(format!("key file `{shown}` is not a regular file")));
    }
    if meta.len() > MAX_KEY_FILE_BYTES {
        return Err(key_err(format!(
            "key file `{shown}` is too large to be a trout key ({} bytes, at most {MAX_KEY_FILE_BYTES})",
            meta.len()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(key_err(format!(
                "key file `{shown}` is accessible by group or others (mode {mode:03o}); run `chmod 600 {shown}`"
            )));
        }
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(io)?;
    let what = format!("key file `{shown}`");
    let key = match std::str::from_utf8(&bytes) {
        Ok(text) => parse_seed(text.strip_suffix('\n').unwrap_or(text), &what),
        Err(_) => Err(not_a_key(&what)),
    };
    bytes.fill(0);
    key
}

/// Loads a private key from the environment variable `var` (CI uses `TROUT_INDEX_KEY`).
pub fn signing_key_from_env(var: &str) -> Result<SigningKey> {
    let what = format!("environment variable `{var}`");
    match std::env::var(var) {
        Ok(text) => parse_seed(text.trim(), &what),
        Err(std::env::VarError::NotPresent) => Err(key_err(format!("{what} is not set"))),
        Err(std::env::VarError::NotUnicode(_)) => Err(not_a_key(&what)),
    }
}

fn not_a_key(what: &str) -> RegistryError {
    key_err(format!(
        "{what} is not a trout Ed25519 key (expected `{SEED_PREFIX}<base64 of a 32-byte seed>`)"
    ))
}

/// Parses `trout-ed25519-seed:<base64>`. Errors name `what` and never echo the text.
pub(crate) fn parse_seed(text: &str, what: &str) -> Result<SigningKey> {
    let mut raw = text
        .strip_prefix(SEED_PREFIX)
        .and_then(|b64| b64_decode(b64).ok())
        .ok_or_else(|| not_a_key(what))?;
    let key = <[u8; 32]>::try_from(raw.as_slice()).map(|mut seed| {
        let key = SigningKey::from_bytes(&seed);
        seed.fill(0);
        key
    });
    raw.fill(0);
    key.map_err(|_| not_a_key(what))
}

// ---------------------------------------------------------------------------
// Roots
// ---------------------------------------------------------------------------

/// Builds a root document from a policy: a JSON object with exactly the root document
/// fields except `type` and `format` (any whitespace and key order).
pub fn root_from_policy(policy_json: &[u8]) -> Result<RootDoc> {
    root_from_policy_with_sigstore(policy_json, None)
}

/// Like [`root_from_policy`], but when `sigstore` is given the policy must omit its
/// `sigstore` field and the root uses `sigstore` instead.
pub fn root_from_policy_with_sigstore(
    policy_json: &[u8],
    sigstore: Option<SigstoreTrust>,
) -> Result<RootDoc> {
    let v = crate::json::parse(policy_json)?;
    let Some(fields) = v.as_object() else {
        return err(ErrorKind::Schema, "root policy: expected a JSON object");
    };
    let mut map = fields.clone();
    if let Some(unknown) = map.keys().find(|k| !POLICY_FIELDS.contains(&k.as_str())) {
        return err(
            ErrorKind::Schema,
            format!(
                "root policy: unknown field `{unknown}` (a policy has exactly the root fields except `type` and `format`)"
            ),
        );
    }
    if sigstore.is_some() {
        if map.contains_key("sigstore") {
            return err(
                ErrorKind::Schema,
                "root policy: `sigstore` comes from the Sigstore trusted root; remove it from the policy",
            );
        }
        let empty = || Value::Array(Vec::new());
        map.insert(
            "sigstore".into(),
            obj([
                ("fulcio_certs", empty()),
                ("rekor_logs", empty()),
                ("oidc_issuers", empty()),
            ]),
        );
    }
    if let Some(missing) = POLICY_FIELDS.iter().find(|f| !map.contains_key(**f)) {
        return err(
            ErrorKind::Schema,
            format!("root policy: missing field `{missing}`"),
        );
    }
    map.insert("type".into(), s(TYPE_ROOT));
    map.insert("format".into(), int(FORMAT_V1));
    let bytes = Value::Object(map).to_document_bytes();
    let mut root = RootDoc::parse(&bytes)?;
    // The root format ignores unknown nested fields; a policy must not rely on that.
    if root.to_bytes() != bytes {
        return err(
            ErrorKind::Schema,
            "root policy: a nested object has a field the root format does not define",
        );
    }
    if let Some(trust) = sigstore {
        root.sigstore = trust;
        return checked_roundtrip(root);
    }
    Ok(root)
}

/// Returns `root` if its canonical bytes parse back to the same root, so the document
/// written and signed is exactly the one built.
fn checked_roundtrip(root: RootDoc) -> Result<RootDoc> {
    let reparsed = RootDoc::parse(&root.to_bytes()).map_err(|e| {
        RegistryError::new(
            ErrorKind::Schema,
            format!(
                "root policy: the root with Sigstore trust does not re-parse: {}",
                e.message
            ),
        )
    })?;
    if reparsed != root {
        return err(
            ErrorKind::Schema,
            "root policy: the root with Sigstore trust does not re-parse to the same root",
        );
    }
    Ok(root)
}

/// Signs `doc_bytes` with `key` and returns the updated `.sig` file: an existing
/// signature by the same key is replaced, and entries are sorted by key id.
pub fn add_signature(
    doc_bytes: &[u8],
    sig_file: Option<&[u8]>,
    key: &SigningKey,
) -> Result<Vec<u8>> {
    let mut sigs = match sig_file {
        Some(bytes) => SigFile::parse(bytes)?,
        None => SigFile::default(),
    };
    let keyid = key_id(&key.verifying_key().to_bytes());
    sigs.signatures.retain(|e| e.keyid != keyid);
    sigs.signatures.push(SigEntry {
        keyid,
        sig: key.sign(doc_bytes).to_bytes(),
    });
    sigs.signatures.sort_by(|a, b| a.keyid.cmp(&b.keyid));
    Ok(sigs.to_bytes())
}

/// Checks a signed root `(bytes, sig)`. Without `prev` it must be a valid anchor
/// (self-signed by a threshold of its own root keys). With `prev` (itself a valid anchor)
/// it must be the direct successor: signed by a threshold of both key sets and keeping
/// every owner override. Missing signatures are reported as `Root`.
pub fn check_root(prev: Option<(&[u8], &[u8])>, next: (&[u8], &[u8])) -> Result<RootDoc> {
    let as_root = |e: RegistryError| match e.kind {
        ErrorKind::Signature => RegistryError::new(ErrorKind::Root, e.message),
        _ => e,
    };
    let anchor = |(bytes, sig): (&[u8], &[u8])| {
        let id = RootDoc::parse(bytes)?.registry_id;
        verify_anchor(bytes, sig, &id).map_err(as_root)
    };
    match prev {
        None => anchor(next),
        Some(prev) => {
            let current = anchor(prev)
                .map_err(|e| RegistryError::new(e.kind, format!("previous root: {}", e.message)))?;
            verify_successor(&current, next.0, next.1).map_err(as_root)
        }
    }
}

// ---------------------------------------------------------------------------
// Sigstore trusted root
// ---------------------------------------------------------------------------

/// Converts a Sigstore `trusted_root.json` into root trust: every Fulcio CA chain valid
/// now, the Rekor v1 log at [`REKOR_V1_URL`] (with checkpoint origin `rekor_origin`), and
/// the GitHub Actions OIDC issuer.
pub fn root_from_sigstore_trusted_root(
    trusted_root_json: &[u8],
    rekor_origin: &str,
) -> Result<SigstoreTrust> {
    trusted_root_at(trusted_root_json, rekor_origin, SystemClock.now())
}

fn schema<T>(message: impl Into<String>) -> Result<T> {
    err(ErrorKind::Schema, message)
}

fn trusted_root_at(json: &[u8], origin: &str, now: UnixTime) -> Result<SigstoreTrust> {
    let origin_ok = origin
        .split_once(" - ")
        .is_some_and(|(name, id)| !name.is_empty() && !id.is_empty())
        && !origin.chars().any(char::is_control);
    if !origin_ok {
        return schema(format!(
            "Rekor origin {origin:?} is not a checkpoint origin line (for example `rekor.sigstore.dev - 1193050959916656506`)"
        ));
    }
    let v = crate::json::parse(json)?;
    let f = Fields::new("trusted root", &v)?;

    let mut fulcio_certs: Vec<Vec<u8>> = Vec::new();
    for ca in f.array("certificateAuthorities")? {
        let caf = Fields::new("certificateAuthorities", ca)?;
        if !valid_now(&caf.object("validFor")?, now)? {
            continue;
        }
        let mut chain: Vec<(Vec<u8>, x509_cert::Certificate)> = Vec::new();
        for c in caf.object("certChain")?.array("certificates")? {
            let der = b64_decode(Fields::new("certificates", c)?.str("rawBytes")?)?;
            let Ok(cert) = x509_cert::Certificate::from_der(&der) else {
                return schema("trusted root: a Fulcio certificate is not DER X.509");
            };
            chain.push((der, cert));
        }
        // Each certificate must be issued by the next one: the issuer name equals the
        // next subject name and the next key verifies the signature.
        for (i, pair) in chain.windows(2).enumerate() {
            let ((child_der, child), (_, issuer)) = (&pair[0], &pair[1]);
            if !signed_by(child_der, child, issuer) {
                return schema(format!(
                    "trusted root: Fulcio chain certificate {i} is not issued by certificate {}",
                    i + 1
                ));
            }
        }
        for (der, _) in chain {
            if !fulcio_certs.contains(&der) {
                fulcio_certs.push(der);
            }
        }
    }
    if fulcio_certs.is_empty() {
        return schema("trusted root: no Fulcio certificate authority is valid now");
    }

    let mut rekor_logs = Vec::new();
    for l in f.array("tlogs")? {
        let lf = Fields::new("tlogs", l)?;
        if lf.str("baseUrl")? != REKOR_V1_URL {
            continue;
        }
        if let Some(alg) = lf.opt_str("hashAlgorithm")?
            && alg != "SHA2_256"
        {
            return schema(format!(
                "trusted root: the Rekor v1 log's hashAlgorithm is `{alg}`, not SHA2_256"
            ));
        }
        let pk = lf.object("publicKey")?;
        if !valid_now(&pk.object("validFor")?, now)? {
            continue;
        }
        if pk.str("keyDetails")? != "PKIX_ECDSA_P256_SHA_256" {
            return schema("trusted root: the Rekor v1 key is not ECDSA P-256");
        }
        let der = b64_decode(pk.str("rawBytes")?)?;
        if p256::ecdsa::VerifyingKey::from_public_key_der(&der).is_err() {
            return schema("trusted root: the Rekor v1 key is not a P-256 public key");
        }
        let log = RekorLog {
            origin: origin.to_string(),
            public_key_der: der,
        };
        if b64_decode(lf.object("logId")?.str("keyId")?)? != log_key_id(&log) {
            return schema("trusted root: the Rekor v1 log id does not match its public key");
        }
        rekor_logs.push(log);
    }
    if rekor_logs.len() != 1 {
        return schema(format!(
            "trusted root: expected one Rekor v1 log ({REKOR_V1_URL}) valid now, found {}",
            rekor_logs.len()
        ));
    }
    Ok(SigstoreTrust {
        fulcio_certs,
        rekor_logs,
        oidc_issuers: vec![GITHUB_ISSUER.to_string()],
    })
}

/// True when a `validFor` time range (`start`, optional `end`) contains `now`.
fn valid_now(range: &Fields<'_>, now: UnixTime) -> Result<bool> {
    let start = parse_proto_time(range.str("start")?)?;
    let end = match range.opt_str("end")? {
        Some(e) => Some(parse_proto_time(e)?),
        None => None,
    };
    Ok(start <= now && end.is_none_or(|e| now <= e))
}

/// Parses a protobuf JSON timestamp, `YYYY-MM-DDTHH:MM:SS[.fraction]Z`, dropping the
/// fraction.
pub(crate) fn parse_proto_time(text: &str) -> Result<UnixTime> {
    let bad = || schema(format!("invalid timestamp `{text}`"));
    let Some(body) = text.strip_suffix('Z') else {
        return bad();
    };
    let secs = match body.split_once('.') {
        None => body,
        Some((secs, frac)) => {
            if frac.is_empty() || frac.len() > 9 || !frac.bytes().all(|b| b.is_ascii_digit()) {
                return bad();
            }
            secs
        }
    };
    parse_time(&format!("{secs}Z"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoding::b64_encode;
    use crate::model::{Authorization, IdentityKind, RekorLog};
    use crate::testkit::{Fixture, ISSUER, ed_key, ed_pub, t};
    use ed25519_dalek::SigningKey;
    use sha2::Digest;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn scratch(label: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("trout-admin-{}-{label}-{n}", std::process::id()));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn keys_json(keys: &[&SigningKey]) -> String {
        keys.iter()
            .map(|k| format!("\"{}\"", b64_encode(&ed_pub(k))))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// A human-written policy (whitespace, unsorted keys) for a root with the given keys.
    fn policy(version: u64, root_keys: &[&SigningKey], threshold: u64, owners: &str) -> String {
        let fx = Fixture::new();
        format!(
            r#"{{
  "version": {version},
  "registry_id": "trout:fixture",
  "expires": "2027-12-31T00:00:00Z",
  "root_keys": {{ "threshold": {threshold}, "keys": [{}] }},
  "index_keys": {{ "threshold": 1, "keys": [{}] }},
  "sigstore": {{
    "fulcio_certs": ["{}"],
    "rekor_logs": [{{ "origin": "{}", "public_key": "{}" }}],
    "oidc_issuers": ["{ISSUER}"]
  }},
  "owners": {owners},
  "reserved": ["trout-internal"],
  "revoked": []
}}
"#,
            keys_json(root_keys),
            keys_json(&[&ed_key(10)]),
            b64_encode(&fx.ca_cert),
            fx.log.origin,
            b64_encode(&fx.log.trusted().public_key_der),
        )
    }

    fn root_doc(version: u64, root_keys: &[&SigningKey], threshold: u64, owners: &str) -> Vec<u8> {
        root_from_policy(policy(version, root_keys, threshold, owners).as_bytes())
            .unwrap()
            .to_bytes()
    }

    fn sign_all(doc: &[u8], keys: &[&SigningKey]) -> Vec<u8> {
        let mut sig: Option<Vec<u8>> = None;
        for k in keys {
            sig = Some(add_signature(doc, sig.as_deref(), k).unwrap());
        }
        sig.unwrap()
    }

    #[test]
    fn keygen_file_is_private() {
        let dir = scratch("keygen");
        let path = dir.join("root-1.key");
        let public = generate_key_file(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("trout-ed25519-seed:") && text.ends_with('\n'));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let key = load_signing_key(&path).unwrap();
        assert_eq!(key.verifying_key().to_bytes(), public);

        // Never overwrites an existing key, and the file is unchanged.
        let e = generate_key_file(&path).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Key);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);

        // Two keys differ (the seed is random).
        let other = generate_key_file(&dir.join("root-2.key")).unwrap();
        assert_ne!(public, other);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Error messages never include the seed.
            let seed = text.trim_end().trim_start_matches("trout-ed25519-seed:");
            for mode in [0o640, 0o604, 0o660] {
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
                let e = load_signing_key(&path).unwrap_err();
                assert_eq!(e.kind, ErrorKind::Key);
                assert!(e.message.contains("chmod 600"), "{e}");
                assert!(!e.message.contains(seed));
            }
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        // Only small regular files are read as keys.
        let e = load_signing_key(&dir).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Key);
        assert!(e.message.contains("not a regular file"), "{e}");
        let big = dir.join("big.key");
        generate_key_file(&big).unwrap();
        let mut padded = std::fs::read(&big).unwrap();
        padded.resize(MAX_KEY_FILE_BYTES as usize + 1, b'\n');
        std::fs::write(&big, &padded).unwrap();
        let e = load_signing_key(&big).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Key);
        assert!(e.message.contains("too large"), "{e}");
        let bad = dir.join("bad.key");
        generate_key_file(&bad).unwrap();
        let mut corrupt = std::fs::read_to_string(&bad).unwrap();
        corrupt.insert(25, '!');
        std::fs::write(&bad, &corrupt).unwrap();
        let e = load_signing_key(&bad).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Key);
        assert!(!e.message.contains(&corrupt.trim_end()[19..]), "{e}");

        // The environment form uses the same encoding.
        assert_eq!(
            parse_seed(text.trim_end(), "test")
                .unwrap()
                .verifying_key()
                .to_bytes(),
            public
        );
        let e = signing_key_from_env("TROUT_ADMIN_TEST_UNSET_KEY_VAR").unwrap_err();
        assert_eq!(e.kind, ErrorKind::Key);
        assert!(e.message.contains("TROUT_ADMIN_TEST_UNSET_KEY_VAR"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn root_policy_roundtrip() {
        let fx = Fixture::new();
        let (a, b) = (ed_key(1), ed_key(2));
        let root = root_from_policy(policy(1, &[&a, &b], 2, "{}").as_bytes()).unwrap();
        assert_eq!(root, fx.root);
        // The output is the canonical document, and parsing it gives the same root.
        let bytes = root.to_bytes();
        assert_eq!(RootDoc::parse(&bytes).unwrap(), root);
        // A policy that is already canonical (minus type/format) gives the same root.
        let owners = r#"{"trout-http": [{"kind": "uri",
            "identity": "https://github.com/petal-labs/trout-http/.github/workflows/publish.yml@refs/tags/v*",
            "issuer": "https://token.actions.githubusercontent.com",
            "not_before": "2026-01-01T00:00:00Z", "not_after": null}]}"#;
        let with_owner = root_from_policy(policy(1, &[&a, &b], 2, owners).as_bytes()).unwrap();
        assert_eq!(
            with_owner.owners["trout-http"],
            vec![Authorization {
                kind: IdentityKind::Uri,
                identity: crate::testkit::workflow_identity("petal-labs/trout-http", "v*"),
                issuer: ISSUER.into(),
                not_before: t("2026-01-01T00:00:00Z"),
                not_after: None,
            }]
        );

        let good = policy(1, &[&a, &b], 2, "{}");
        let schema = |text: &str| root_from_policy(text.as_bytes()).unwrap_err().kind;
        // Unknown, missing and header fields are refused.
        assert_eq!(
            schema(&good.replacen("\"version\"", "\"extra\": 1, \"version\"", 1)),
            ErrorKind::Schema
        );
        assert_eq!(
            schema(&good.replacen("\"revoked\": []", "\"critical\": []", 1)),
            ErrorKind::Schema
        );
        assert_eq!(
            schema(&good.replacen("\"version\"", "\"type\": \"trout.root.v1\", \"version\"", 1)),
            ErrorKind::Schema
        );
        assert_eq!(
            schema(&good.replacen("\"version\"", "\"format\": 1, \"version\"", 1)),
            ErrorKind::Schema
        );
        assert_eq!(
            schema(&good.replacen("  \"reserved\": [\"trout-internal\"],\n", "", 1)),
            ErrorKind::Schema
        );
        // Unknown nested fields are refused too, rather than silently dropped.
        assert_eq!(
            schema(&good.replacen("\"threshold\": 2,", "\"threshold\": 2, \"note\": \"x\",", 1)),
            ErrorKind::Schema
        );
        // Invalid values fail the usual root validation.
        assert_eq!(
            schema(&good.replacen("\"threshold\": 2", "\"threshold\": 3", 1)),
            ErrorKind::Schema
        );
        assert_eq!(
            root_from_policy(b"[1]").unwrap_err().kind,
            ErrorKind::Schema
        );
        assert_eq!(root_from_policy(b"{").unwrap_err().kind, ErrorKind::Json);

        // Sigstore trust may come from a trusted root instead of the policy.
        let trust = fx.root.sigstore.clone();
        let without = good.replacen(
            &good[good.find("  \"sigstore\"").unwrap()..good.find("  \"owners\"").unwrap()],
            "",
            1,
        );
        assert_eq!(
            root_from_policy_with_sigstore(without.as_bytes(), Some(trust.clone())).unwrap(),
            fx.root
        );
        // But not both, and not neither.
        assert_eq!(
            root_from_policy_with_sigstore(good.as_bytes(), Some(trust))
                .unwrap_err()
                .kind,
            ErrorKind::Schema
        );
        assert_eq!(schema(&without), ErrorKind::Schema);
    }

    #[test]
    fn threshold_signing_flow() {
        let (a, b, c) = (ed_key(41), ed_key(42), ed_key(43));
        let doc = root_doc(1, &[&a, &b, &c], 2, "{}");
        let one = add_signature(&doc, None, &a).unwrap();
        assert_eq!(
            check_root(None, (&doc, &one)).unwrap_err().kind,
            ErrorKind::Root
        );
        // Re-signing with the same key replaces its entry instead of adding one.
        let again = add_signature(&doc, Some(&one), &a).unwrap();
        assert_eq!(SigFile::parse(&again).unwrap().signatures.len(), 1);
        assert_eq!(
            check_root(None, (&doc, &again)).unwrap_err().kind,
            ErrorKind::Root
        );
        let two = add_signature(&doc, Some(&one), &c).unwrap();
        let root = check_root(None, (&doc, &two)).unwrap();
        assert_eq!(root.version, 1);
        // Entries are sorted by key id, whatever the signing order.
        let ids: Vec<String> = SigFile::parse(&two)
            .unwrap()
            .signatures
            .into_iter()
            .map(|e| e.keyid)
            .collect();
        let mut sorted = ids.clone();
        sorted.sort();
        assert_eq!(ids, sorted);
        assert_eq!(sign_all(&doc, &[&c, &a]), two);
        // A signature over other bytes does not count.
        let other = root_doc(1, &[&a, &b, &c], 1, "{}");
        let foreign = add_signature(&other, Some(&one), &b).unwrap();
        assert_eq!(
            check_root(None, (&doc, &foreign)).unwrap_err().kind,
            ErrorKind::Root
        );
        // A malformed signature file is refused before signing.
        assert!(add_signature(&doc, Some(b"{}\n"), &a).is_err());
        // An outsider's signature does not count toward the threshold.
        let outsider = add_signature(&doc, Some(&one), &ed_key(44)).unwrap();
        assert_eq!(
            check_root(None, (&doc, &outsider)).unwrap_err().kind,
            ErrorKind::Root
        );
    }

    #[test]
    fn rotation_requires_both_thresholds() {
        let old = [ed_key(51), ed_key(52), ed_key(53)];
        let new = [ed_key(61), ed_key(62), ed_key(63)];
        let old_refs: Vec<&SigningKey> = old.iter().collect();
        let new_refs: Vec<&SigningKey> = new.iter().collect();
        let owner = r#"{"trout-http": []}"#;
        let r1 = root_doc(1, &old_refs, 2, owner);
        let s1 = sign_all(&r1, &old_refs[..2]);
        check_root(None, (&r1, &s1)).unwrap();

        let r2 = root_doc(2, &new_refs, 2, owner);
        let prev = Some((r1.as_slice(), s1.as_slice()));
        let kind = |sig: &[u8]| check_root(prev, (&r2, sig)).unwrap_err().kind;
        assert_eq!(kind(&sign_all(&r2, &new_refs[..2])), ErrorKind::Root);
        assert_eq!(kind(&sign_all(&r2, &old_refs[..2])), ErrorKind::Root);
        assert_eq!(
            kind(&sign_all(&r2, &[&old[0], &new[0], &new[1]])),
            ErrorKind::Root
        );
        let both = sign_all(&r2, &[&old[0], &old[2], &new[1], &new[2]]);
        assert_eq!(check_root(prev, (&r2, &both)).unwrap().version, 2);
        // The new root alone is a valid anchor (self-signed by its own threshold).
        check_root(None, (&r2, &both)).unwrap();

        // Skipping a version is refused.
        let r3 = root_doc(3, &new_refs, 2, owner);
        let s3 = sign_all(&r3, &[&old[0], &old[1], &new[0], &new[1]]);
        assert_eq!(
            check_root(prev, (&r3, &s3)).unwrap_err().kind,
            ErrorKind::Root
        );
        // Dropping an owner override is refused (overrides are permanent).
        let dropped = root_doc(2, &new_refs, 2, "{}");
        let sd = sign_all(&dropped, &[&old[0], &old[1], &new[0], &new[1]]);
        let e = check_root(prev, (&dropped, &sd)).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Root);
        assert!(e.message.contains("override"), "{e}");
        // The previous root must itself be valid.
        let weak = sign_all(&r1, &old_refs[..1]);
        assert_eq!(
            check_root(Some((&r1, &weak)), (&r2, &both))
                .unwrap_err()
                .kind,
            ErrorKind::Root
        );
        // Another registry's root is a substitution.
        let foreign = policy(2, &new_refs, 2, owner).replace("trout:fixture", "trout:other");
        let fr = root_from_policy(foreign.as_bytes()).unwrap().to_bytes();
        let fs = sign_all(&fr, &[&old[0], &old[1], &new[0], &new[1]]);
        assert_eq!(
            check_root(prev, (&fr, &fs)).unwrap_err().kind,
            ErrorKind::Substitution
        );
    }

    /// A Sigstore `trusted_root.json` (public format) built from the fixture CA and log,
    /// with an expired CA, a Rekor v2 log and other entries that must be ignored.
    fn trusted_root_json(fx: &Fixture, rekor_v1_key: &[u8], key_id: &[u8]) -> String {
        let expired = crate::testkit::issue_cert(
            &crate::testkit::CertSpec {
                serial: 2,
                subject: "old fulcio".into(),
                issuer_name: "old fulcio".into(),
                not_before: t("2021-01-01T00:00:00Z"),
                not_after: t("2022-12-31T00:00:00Z"),
                spki: crate::testkit::p384_spki(&fx.ca_key),
                is_ca: true,
                san_uri: None,
                san_is_email: false,
                oidc_issuer: None,
                code_signing: false,
            },
            &fx.ca_key,
        );
        let v2 = crate::testkit::p256_spki(&crate::testkit::p256_key(77));
        format!(
            r#"{{
  "mediaType": "application/vnd.dev.sigstore.trustedroot+json;version=0.1",
  "tlogs": [
    {{
      "baseUrl": "https://log2025-1.rekor.sigstore.dev",
      "hashAlgorithm": "SHA2_256",
      "publicKey": {{ "rawBytes": "{v2}", "keyDetails": "PKIX_ED25519",
                      "validFor": {{ "start": "2025-09-23T00:00:00Z" }} }},
      "logId": {{ "keyId": "{v2id}" }}
    }},
    {{
      "baseUrl": "https://rekor.sigstore.dev",
      "hashAlgorithm": "SHA2_256",
      "publicKey": {{ "rawBytes": "{rk}", "keyDetails": "PKIX_ECDSA_P256_SHA_256",
                      "validFor": {{ "start": "2021-01-12T11:53:27.000Z" }} }},
      "logId": {{ "keyId": "{kid}" }}
    }}
  ],
  "certificateAuthorities": [
    {{
      "subject": {{ "organization": "sigstore.dev", "commonName": "sigstore" }},
      "uri": "https://fulcio.sigstore.dev",
      "certChain": {{ "certificates": [{{ "rawBytes": "{old}" }}] }},
      "validFor": {{ "start": "2021-03-07T03:20:29.000Z", "end": "2022-12-31T23:59:59.999Z" }}
    }},
    {{
      "subject": {{ "organization": "sigstore.dev", "commonName": "sigstore" }},
      "uri": "https://fulcio.sigstore.dev",
      "certChain": {{ "certificates": [{{ "rawBytes": "{ca}" }}] }},
      "validFor": {{ "start": "2022-04-13T20:06:15.000Z" }}
    }}
  ],
  "ctlogs": [
    {{
      "baseUrl": "https://ctfe.sigstore.dev/test",
      "hashAlgorithm": "SHA2_256",
      "publicKey": {{ "rawBytes": "{v2}", "keyDetails": "PKIX_ECDSA_P256_SHA_256",
                      "validFor": {{ "start": "2021-03-14T00:00:00.000Z" }} }},
      "logId": {{ "keyId": "{v2id}" }}
    }}
  ],
  "timestampAuthorities": []
}}
"#,
            v2 = b64_encode(&v2),
            v2id = b64_encode(&sha2::Sha256::digest(&v2)),
            rk = b64_encode(rekor_v1_key),
            kid = b64_encode(key_id),
            old = b64_encode(&expired),
            ca = b64_encode(&fx.ca_cert),
        )
    }

    #[test]
    fn trusted_root_conversion() {
        let fx = Fixture::new();
        let key = fx.log.trusted().public_key_der;
        let id = sha2::Sha256::digest(&key);
        let origin = "rekor.sigstore.dev - 1193050959916656506";
        let json = trusted_root_json(&fx, &key, &id);
        let trust = root_from_sigstore_trusted_root(json.as_bytes(), origin).unwrap();
        assert_eq!(
            trust,
            SigstoreTrust {
                fulcio_certs: vec![fx.ca_cert.clone()],
                rekor_logs: vec![RekorLog {
                    origin: origin.into(),
                    public_key_der: key.clone(),
                }],
                oidc_issuers: vec![ISSUER.into()],
            }
        );
        // The result drops into a root policy unchanged.
        let root = RootDoc {
            sigstore: trust,
            ..fx.root.clone()
        };
        assert_eq!(RootDoc::parse(&root.to_bytes()).unwrap(), root);

        let fail = |json: &str, origin: &str| {
            root_from_sigstore_trusted_root(json.as_bytes(), origin)
                .unwrap_err()
                .kind
        };
        // A log id that does not match the key is refused.
        assert_eq!(
            fail(&trusted_root_json(&fx, &key, &[0; 32]), origin),
            ErrorKind::Schema
        );
        // No Rekor v1 log, or no current Fulcio CA, is refused.
        assert_eq!(
            fail(
                &json.replace(
                    "\"https://rekor.sigstore.dev\"",
                    "\"https://rekor.example\""
                ),
                origin
            ),
            ErrorKind::Schema
        );
        assert_eq!(
            fail(
                &json.replace(
                    "\"start\": \"2022-04-13T20:06:15.000Z\"",
                    "\"start\": \"2022-04-13T20:06:15.000Z\", \"end\": \"2023-01-01T00:00:00Z\""
                ),
                origin
            ),
            ErrorKind::Schema
        );
        // The origin must be a checkpoint origin line.
        assert_eq!(fail(&json, ""), ErrorKind::Schema);
        assert_eq!(fail(&json, "rekor.sigstore.dev\n- 1"), ErrorKind::Schema);
        assert_eq!(fail("{", origin), ErrorKind::Json);
    }

    /// A CA certificate for the trusted-root chain tests, signed by `issuer_key`.
    fn chain_cert(
        serial: u64,
        subject: &str,
        issuer_name: &str,
        key: &p384::ecdsa::SigningKey,
        issuer_key: &p384::ecdsa::SigningKey,
    ) -> Vec<u8> {
        crate::testkit::issue_cert(
            &crate::testkit::CertSpec {
                serial,
                subject: subject.into(),
                issuer_name: issuer_name.into(),
                not_before: t("2025-01-01T00:00:00Z"),
                not_after: t("2036-01-01T00:00:00Z"),
                spki: crate::testkit::p384_spki(key),
                is_ca: true,
                san_uri: None,
                san_is_email: false,
                oidc_issuer: None,
                code_signing: false,
            },
            issuer_key,
        )
    }

    #[test]
    fn trusted_root_fulcio_chains_must_link() {
        let fx = Fixture::new();
        let key = fx.log.trusted().public_key_der;
        let id = sha2::Sha256::digest(&key);
        let origin = "rekor.sigstore.dev - 1193050959916656506";
        let json = trusted_root_json(&fx, &key, &id);
        let ca = b64_encode(&fx.ca_cert);
        let one = format!("[{{ \"rawBytes\": \"{ca}\" }}]");
        assert!(json.contains(&one));
        let with_chain = |certs: &[&Vec<u8>]| {
            let list: Vec<String> = certs
                .iter()
                .map(|c| format!("{{ \"rawBytes\": \"{}\" }}", b64_encode(c)))
                .collect();
            json.replace(&one, &format!("[{}]", list.join(", ")))
        };
        let convert = |json: &str| root_from_sigstore_trusted_root(json.as_bytes(), origin);

        let int_key = crate::testkit::p384_key(91);
        let intermediate = chain_cert(
            7,
            "trout fixture intermediate",
            "trout fixture fulcio",
            &int_key,
            &fx.ca_key,
        );
        // intermediate -> CA: accepted, both kept.
        let trust = convert(&with_chain(&[&intermediate, &fx.ca_cert])).unwrap();
        assert_eq!(
            trust.fulcio_certs,
            vec![intermediate.clone(), fx.ca_cert.clone()]
        );
        // Reversed order: the CA is not issued by the intermediate.
        let e = convert(&with_chain(&[&fx.ca_cert, &intermediate])).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Schema);
        assert!(e.message.contains("not issued by"), "{}", e.message);
        // The next certificate has another subject.
        let other_key = crate::testkit::p384_key(92);
        let other = chain_cert(8, "another ca", "another ca", &other_key, &other_key);
        let e = convert(&with_chain(&[&intermediate, &other])).unwrap_err();
        assert!(e.message.contains("not issued by"), "{}", e.message);
        // Same subject, different key: the names match but the signature does not verify.
        let forged = chain_cert(
            9,
            "trout fixture fulcio",
            "trout fixture fulcio",
            &other_key,
            &other_key,
        );
        let e = convert(&with_chain(&[&intermediate, &forged])).unwrap_err();
        assert!(e.message.contains("not issued by"), "{}", e.message);
    }

    #[test]
    fn trusted_root_rekor_hash_algorithm_must_be_sha256() {
        let fx = Fixture::new();
        let key = fx.log.trusted().public_key_der;
        let id = sha2::Sha256::digest(&key);
        let origin = "rekor.sigstore.dev - 1193050959916656506";
        let json = trusted_root_json(&fx, &key, &id);
        let v1 =
            "\"baseUrl\": \"https://rekor.sigstore.dev\",\n      \"hashAlgorithm\": \"SHA2_256\",";
        assert!(json.contains(v1));
        let sha384 = json.replace(v1, &v1.replace("SHA2_256", "SHA2_384"));
        let e = root_from_sigstore_trusted_root(sha384.as_bytes(), origin).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Schema);
        assert!(e.message.contains("hashAlgorithm"), "{}", e.message);
        // Absent is accepted (the field is optional in the trusted root format).
        let absent = json.replace(v1, "\"baseUrl\": \"https://rekor.sigstore.dev\",");
        assert!(root_from_sigstore_trusted_root(absent.as_bytes(), origin).is_ok());
    }

    #[test]
    fn substituted_trust_must_survive_a_reparse() {
        let fx = Fixture::new();
        // A root that round-trips is returned unchanged.
        let ok = checked_roundtrip(fx.root.clone()).unwrap();
        assert_eq!(ok, fx.root);
        // A root whose canonical bytes parse differently (here: version 0) is refused.
        let bad = RootDoc {
            version: 0,
            ..fx.root.clone()
        };
        let e = checked_roundtrip(bad).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Schema);
        assert!(e.message.contains("re-parse"), "{}", e.message);
    }

    #[test]
    fn fractional_timestamps() {
        assert_eq!(
            parse_proto_time("2022-12-31T23:59:59.999Z").unwrap(),
            t("2022-12-31T23:59:59Z")
        );
        assert_eq!(
            parse_proto_time("2021-01-12T11:53:27Z").unwrap(),
            t("2021-01-12T11:53:27Z")
        );
        assert!(parse_proto_time("2021-01-12T11:53:27.Z").is_err());
        assert!(parse_proto_time("2021-01-12T11:53:27+00:00").is_err());
    }
}
