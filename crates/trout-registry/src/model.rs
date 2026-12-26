//! Registry document models, parsing and serialization.
//!
//! Every document is canonical JSON carrying `type`, `format`, `registry_id` and an
//! optional `critical` list. `type` is the domain separator for signatures; an unknown
//! field is ignored unless it is named in `critical`.

use crate::encoding::{UnixTime, b64_decode, b64_encode, format_time, is_sha256_hex, parse_time};
use crate::error::{ErrorKind, Result, err};
use crate::json::{Value, int, obj, parse_document, s};
use crate::name::{PackageName, validate_registry_id, validate_version};
use std::collections::BTreeMap;

pub const FORMAT_V1: i128 = 1;
pub const PROTOCOL_V1: i128 = 1;

pub const TYPE_ROOT: &str = "trout.root.v1";
pub const TYPE_REGISTRY: &str = "trout.registry.v1";
pub const TYPE_INDEX: &str = "trout.index.v1";
pub const TYPE_RELEASE: &str = "trout.release.v1";

const COMMON_FIELDS: &[&str] = &["type", "format", "registry_id", "critical"];

// ---------------------------------------------------------------------------
// Field access helpers
// ---------------------------------------------------------------------------

pub(crate) struct Fields<'a> {
    what: &'a str,
    map: &'a BTreeMap<String, Value>,
}

impl<'a> Fields<'a> {
    pub(crate) fn new(what: &'a str, v: &'a Value) -> Result<Self> {
        match v.as_object() {
            Some(map) => Ok(Self { what, map }),
            None => err(ErrorKind::Schema, format!("{what}: expected a JSON object")),
        }
    }

    fn missing<T>(&self, key: &str, ty: &str) -> Result<T> {
        err(
            ErrorKind::Schema,
            format!(
                "{}: missing or invalid required field `{key}` (expected {ty})",
                self.what
            ),
        )
    }

    pub(crate) fn get(&self, key: &str) -> Option<&'a Value> {
        self.map.get(key)
    }

    pub(crate) fn str(&self, key: &str) -> Result<&'a str> {
        match self.map.get(key).and_then(Value::as_str) {
            Some(v) => Ok(v),
            None => self.missing(key, "string"),
        }
    }

    pub(crate) fn opt_str(&self, key: &str) -> Result<Option<&'a str>> {
        match self.map.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Str(v)) => Ok(Some(v)),
            Some(_) => self.missing(key, "string or null"),
        }
    }

    pub(crate) fn uint(&self, key: &str) -> Result<u64> {
        match self.map.get(key).and_then(Value::as_int) {
            Some(n) if (0..=u64::MAX as i128).contains(&n) => Ok(n as u64),
            _ => self.missing(key, "non-negative integer"),
        }
    }

    pub(crate) fn bool(&self, key: &str) -> Result<bool> {
        match self.map.get(key).and_then(Value::as_bool) {
            Some(b) => Ok(b),
            None => self.missing(key, "boolean"),
        }
    }

    pub(crate) fn time(&self, key: &str) -> Result<UnixTime> {
        parse_time(self.str(key)?)
    }

    pub(crate) fn array(&self, key: &str) -> Result<&'a [Value]> {
        match self.map.get(key).and_then(Value::as_array) {
            Some(a) => Ok(a),
            None => self.missing(key, "array"),
        }
    }

    pub(crate) fn object(&self, key: &'a str) -> Result<Fields<'a>> {
        match self.map.get(key) {
            Some(v @ Value::Object(_)) => Fields::new(key, v),
            _ => self.missing(key, "object"),
        }
    }

    pub(crate) fn str_list(&self, key: &str) -> Result<Vec<String>> {
        let mut out = Vec::new();
        for item in self.array(key)? {
            match item.as_str() {
                Some(v) => out.push(v.to_string()),
                None => return self.missing(key, "array of strings"),
            }
        }
        Ok(out)
    }

    pub(crate) fn sha256(&self, key: &str) -> Result<String> {
        let v = self.str(key)?;
        if is_sha256_hex(v) {
            Ok(v.to_string())
        } else {
            self.missing(key, "lowercase hex SHA-256")
        }
    }

    pub(crate) fn prefixed_sha256(&self, key: &str) -> Result<String> {
        let v = self.str(key)?;
        match v.strip_prefix("sha256:") {
            Some(h) if is_sha256_hex(h) => Ok(v.to_string()),
            _ => self.missing(key, "`sha256:<hex>`"),
        }
    }
}

/// Validates the common header and returns the field accessor.
fn header<'a>(v: &'a Value, doc_type: &'a str, known: &[&str]) -> Result<(Fields<'a>, String)> {
    let f = Fields::new(doc_type, v)?;
    let ty = f.str("type")?;
    if ty != doc_type {
        return err(
            ErrorKind::Substitution,
            format!("expected document type `{doc_type}`, found `{ty}`"),
        );
    }
    let format = f.uint("format")?;
    if i128::from(format) != FORMAT_V1 {
        return err(
            ErrorKind::Unsupported,
            format!("{doc_type}: unsupported format {format} (this client supports {FORMAT_V1})"),
        );
    }
    let registry_id = f.str("registry_id")?.to_string();
    validate_registry_id(&registry_id)?;
    if f.get("critical").is_some() {
        for c in f.str_list("critical")? {
            if !known.contains(&c.as_str()) && !COMMON_FIELDS.contains(&c.as_str()) {
                return err(
                    ErrorKind::Unsupported,
                    format!(
                        "{doc_type}: unknown critical field `{c}`; upgrade trout to read this registry"
                    ),
                );
            }
        }
    }
    Ok((f, registry_id))
}

fn common(doc_type: &str, registry_id: &str) -> BTreeMap<String, Value> {
    let mut m = BTreeMap::new();
    m.insert("type".into(), s(doc_type));
    m.insert("format".into(), int(FORMAT_V1));
    m.insert("registry_id".into(), s(registry_id));
    m
}

fn str_array(items: &[String]) -> Value {
    Value::Array(items.iter().map(|i| s(i.as_str())).collect())
}

fn opt(v: &Option<String>) -> Value {
    v.as_ref().map_or(Value::Null, |x| s(x.as_str()))
}

// ---------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------

/// An Ed25519 key set with a signature threshold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeySet {
    pub threshold: u64,
    /// Raw 32-byte Ed25519 public keys.
    pub keys: Vec<[u8; 32]>,
}

impl KeySet {
    fn parse(f: &Fields<'_>, key: &str) -> Result<Self> {
        let o = f.object(key)?;
        let threshold = o.uint("threshold")?;
        let mut keys = Vec::new();
        for k in o.str_list("keys")? {
            let raw = b64_decode(&k)?;
            let Ok(arr) = <[u8; 32]>::try_from(raw.as_slice()) else {
                return err(
                    ErrorKind::Schema,
                    format!("{key}: Ed25519 keys must be 32 bytes"),
                );
            };
            if keys.contains(&arr) {
                return err(ErrorKind::Schema, format!("{key}: duplicate key"));
            }
            keys.push(arr);
        }
        if threshold == 0 || threshold as usize > keys.len() {
            return err(
                ErrorKind::Schema,
                format!("{key}: threshold must be between 1 and the number of keys"),
            );
        }
        Ok(Self { threshold, keys })
    }

    fn to_value(&self) -> Value {
        obj([
            ("threshold", int(self.threshold)),
            (
                "keys",
                Value::Array(self.keys.iter().map(|k| s(b64_encode(k))).collect()),
            ),
        ])
    }
}

// ---------------------------------------------------------------------------
// Root
// ---------------------------------------------------------------------------

/// A Rekor transparency log trusted by the root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RekorLog {
    /// Checkpoint origin line, e.g. `rekor.sigstore.dev - 1193050959916656506`.
    pub origin: String,
    /// PKIX (SubjectPublicKeyInfo) DER of the log's ECDSA P-256 key.
    pub public_key_der: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SigstoreTrust {
    /// Fulcio CA certificates (DER), roots and intermediates.
    pub fulcio_certs: Vec<Vec<u8>>,
    pub rekor_logs: Vec<RekorLog>,
    pub oidc_issuers: Vec<String>,
}

/// The kind of certificate identity (subject alternative name).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IdentityKind {
    /// A URI, such as a GitHub Actions workflow identity.
    Uri,
    /// An email address (a person signing interactively).
    Email,
}

impl IdentityKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Uri => "uri",
            Self::Email => "email",
        }
    }

    pub fn parse(text: &str) -> Result<Self> {
        match text {
            "uri" => Ok(Self::Uri),
            "email" => Ok(Self::Email),
            other => err(
                ErrorKind::Schema,
                format!("unknown identity kind `{other}` (expected `uri` or `email`)"),
            ),
        }
    }
}

/// One authorization for a publisher identity, valid over a signing-time window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Authorization {
    /// The identity kind; a signer's certificate identity must be of the same kind.
    pub kind: IdentityKind,
    /// For `uri`: a Fulcio SAN URI pattern where `*` may appear only after the last `@`
    /// (the repository and workflow path must match exactly). For `email`: an exact address.
    pub identity: String,
    /// The OIDC issuer that must have certified this identity.
    pub issuer: String,
    pub not_before: UnixTime,
    pub not_after: Option<UnixTime>,
}

/// Parses a list of authorizations (`what` names the list in error messages).
pub(crate) fn parse_authorizations(what: &str, items: &[Value]) -> Result<Vec<Authorization>> {
    let mut auths = Vec::new();
    for a in items {
        let af = Fields::new("owners", a)?;
        let not_before = af.time("not_before")?;
        let not_after = match af.opt_str("not_after")? {
            Some(t) => Some(parse_time(t)?),
            None => None,
        };
        if not_after.is_some_and(|na| na <= not_before) {
            return err(ErrorKind::Schema, format!("{what}: empty validity window"));
        }
        let kind = IdentityKind::parse(af.str("kind")?)?;
        let identity = af.str("identity")?.to_string();
        if kind == IdentityKind::Email && identity.contains('*') {
            return err(
                ErrorKind::Schema,
                format!("{what}: email identities cannot use wildcards"),
            );
        }
        auths.push(Authorization {
            kind,
            identity,
            issuer: af.str("issuer")?.to_string(),
            not_before,
            not_after,
        });
    }
    Ok(auths)
}

pub(crate) fn authorizations_value(auths: &[Authorization]) -> Value {
    Value::Array(
        auths
            .iter()
            .map(|a| {
                obj([
                    ("kind", s(a.kind.as_str())),
                    ("identity", s(a.identity.as_str())),
                    ("issuer", s(a.issuer.as_str())),
                    ("not_before", s(format_time(a.not_before))),
                    ("not_after", opt(&a.not_after.map(format_time))),
                ])
            })
            .collect(),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revocation {
    pub name: String,
    pub version: String,
    pub record_sha256: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootDoc {
    pub registry_id: String,
    pub version: u64,
    pub expires: UnixTime,
    pub root_keys: KeySet,
    pub index_keys: KeySet,
    pub sigstore: SigstoreTrust,
    pub owners: BTreeMap<String, Vec<Authorization>>,
    pub reserved: Vec<String>,
    pub revoked: Vec<Revocation>,
}

const ROOT_FIELDS: &[&str] = &[
    "version",
    "expires",
    "root_keys",
    "index_keys",
    "sigstore",
    "owners",
    "reserved",
    "revoked",
];

impl RootDoc {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let v = parse_document(bytes)?;
        let (f, registry_id) = header(&v, TYPE_ROOT, ROOT_FIELDS)?;
        let version = f.uint("version")?;
        if version == 0 {
            return err(ErrorKind::Schema, "root version must start at 1");
        }
        let sig = f.object("sigstore")?;
        let mut fulcio_certs = Vec::new();
        for c in sig.str_list("fulcio_certs")? {
            fulcio_certs.push(b64_decode(&c)?);
        }
        let mut rekor_logs = Vec::new();
        for l in sig.array("rekor_logs")? {
            let lf = Fields::new("rekor_logs", l)?;
            rekor_logs.push(RekorLog {
                origin: lf.str("origin")?.to_string(),
                public_key_der: b64_decode(lf.str("public_key")?)?,
            });
        }
        let sigstore = SigstoreTrust {
            fulcio_certs,
            rekor_logs,
            oidc_issuers: sig.str_list("oidc_issuers")?,
        };
        let mut owners = BTreeMap::new();
        let of = f.object("owners")?;
        for (name, list) in of.map {
            PackageName::parse(name)?;
            let Some(items) = list.as_array() else {
                return err(ErrorKind::Schema, format!("owners.{name}: expected array"));
            };
            owners.insert(
                name.clone(),
                parse_authorizations(&format!("owners.{name}"), items)?,
            );
        }
        let reserved = f.str_list("reserved")?;
        for r in &reserved {
            PackageName::parse(r)?;
        }
        let mut revoked = Vec::new();
        for r in f.array("revoked")? {
            let rf = Fields::new("revoked", r)?;
            let name = rf.str("name")?.to_string();
            PackageName::parse(&name)?;
            let version = rf.str("version")?.to_string();
            validate_version(&version)?;
            revoked.push(Revocation {
                name,
                version,
                record_sha256: rf.sha256("record_sha256")?,
                reason: rf.str("reason")?.to_string(),
            });
        }
        Ok(Self {
            registry_id,
            version,
            expires: f.time("expires")?,
            root_keys: KeySet::parse(&f, "root_keys")?,
            index_keys: KeySet::parse(&f, "index_keys")?,
            sigstore,
            owners,
            reserved,
            revoked,
        })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut m = common(TYPE_ROOT, &self.registry_id);
        m.insert("version".into(), int(self.version));
        m.insert("expires".into(), s(format_time(self.expires)));
        m.insert("root_keys".into(), self.root_keys.to_value());
        m.insert("index_keys".into(), self.index_keys.to_value());
        m.insert(
            "sigstore".into(),
            obj([
                (
                    "fulcio_certs",
                    Value::Array(
                        self.sigstore
                            .fulcio_certs
                            .iter()
                            .map(|c| s(b64_encode(c)))
                            .collect(),
                    ),
                ),
                (
                    "rekor_logs",
                    Value::Array(
                        self.sigstore
                            .rekor_logs
                            .iter()
                            .map(|l| {
                                obj([
                                    ("origin", s(l.origin.as_str())),
                                    ("public_key", s(b64_encode(&l.public_key_der))),
                                ])
                            })
                            .collect(),
                    ),
                ),
                ("oidc_issuers", str_array(&self.sigstore.oidc_issuers)),
            ]),
        );
        m.insert(
            "owners".into(),
            Value::Object(
                self.owners
                    .iter()
                    .map(|(n, auths)| (n.clone(), authorizations_value(auths)))
                    .collect(),
            ),
        );
        m.insert("reserved".into(), str_array(&self.reserved));
        m.insert(
            "revoked".into(),
            Value::Array(
                self.revoked
                    .iter()
                    .map(|r| {
                        obj([
                            ("name", s(r.name.as_str())),
                            ("version", s(r.version.as_str())),
                            ("record_sha256", s(r.record_sha256.as_str())),
                            ("reason", s(r.reason.as_str())),
                        ])
                    })
                    .collect(),
            ),
        );
        Value::Object(m).to_document_bytes()
    }

    pub fn revocation(
        &self,
        name: &str,
        version: &str,
        record_sha256: &str,
    ) -> Option<&Revocation> {
        self.revoked
            .iter()
            .find(|r| r.name == name && (r.version == version || r.record_sha256 == record_sha256))
    }
}

// ---------------------------------------------------------------------------
// Registry bootstrap
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryDoc {
    pub registry_id: String,
    pub generation: u64,
    pub expires: UnixTime,
    pub protocol: u64,
    pub root_version: u64,
    /// Digest-prefix (lowercase hex, or `*`) to absolute `https://` base URL ending in `/`.
    pub blob_routes: BTreeMap<String, String>,
}

const REGISTRY_FIELDS: &[&str] = &[
    "generation",
    "expires",
    "protocol",
    "root_version",
    "blob_routes",
];

impl RegistryDoc {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let v = parse_document(bytes)?;
        let (f, registry_id) = header(&v, TYPE_REGISTRY, REGISTRY_FIELDS)?;
        let protocol = f.uint("protocol")?;
        if i128::from(protocol) != PROTOCOL_V1 {
            return err(
                ErrorKind::Unsupported,
                format!(
                    "registry protocol {protocol} is not supported (this client supports {PROTOCOL_V1})"
                ),
            );
        }
        let mut blob_routes = BTreeMap::new();
        let routes = f.object("blob_routes")?;
        for (prefix, url) in routes.map {
            let Some(url) = url.as_str() else {
                return err(ErrorKind::Schema, "blob_routes values must be strings");
            };
            let prefix_ok = prefix == "*"
                || (!prefix.is_empty()
                    && prefix.len() <= 64
                    && prefix
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
            if !prefix_ok || !url.starts_with("https://") || !url.ends_with('/') {
                return err(
                    ErrorKind::Schema,
                    format!(
                        "invalid blob route `{prefix}` -> `{url}` (need hex prefix or `*`, and an https:// URL ending in `/`)"
                    ),
                );
            }
            blob_routes.insert(prefix.clone(), url.to_string());
        }
        Ok(Self {
            registry_id,
            generation: f.uint("generation")?,
            expires: f.time("expires")?,
            protocol,
            root_version: f.uint("root_version")?,
            blob_routes,
        })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut m = common(TYPE_REGISTRY, &self.registry_id);
        m.insert("generation".into(), int(self.generation));
        m.insert("expires".into(), s(format_time(self.expires)));
        m.insert("protocol".into(), int(self.protocol));
        m.insert("root_version".into(), int(self.root_version));
        m.insert(
            "blob_routes".into(),
            Value::Object(
                self.blob_routes
                    .iter()
                    .map(|(k, v)| (k.clone(), s(v.as_str())))
                    .collect(),
            ),
        );
        Value::Object(m).to_document_bytes()
    }
}

// ---------------------------------------------------------------------------
// Version list
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionEntry {
    pub version: String,
    pub record_sha256: String,
    pub yanked: bool,
    pub yank_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexDoc {
    pub registry_id: String,
    pub name: String,
    pub generation: u64,
    pub expires: UnixTime,
    /// Publisher authorizations claimed for this package, signed by the index key.
    /// Superseded entirely when the root names owners for the package.
    pub owners: Vec<Authorization>,
    pub versions: Vec<VersionEntry>,
}

const INDEX_FIELDS: &[&str] = &["name", "generation", "expires", "owners", "versions"];

impl IndexDoc {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let v = parse_document(bytes)?;
        let (f, registry_id) = header(&v, TYPE_INDEX, INDEX_FIELDS)?;
        let name = f.str("name")?.to_string();
        PackageName::parse(&name)?;
        let mut versions: Vec<VersionEntry> = Vec::new();
        for e in f.array("versions")? {
            let ef = Fields::new("versions", e)?;
            let version = ef.str("version")?.to_string();
            validate_version(&version)?;
            if versions.iter().any(|x| x.version == version) {
                return err(
                    ErrorKind::Schema,
                    format!("{name}: duplicate version {version}"),
                );
            }
            let yanked = ef.bool("yanked")?;
            let yank_reason = ef.opt_str("yank_reason")?.map(str::to_string);
            if !yanked && yank_reason.is_some() {
                return err(
                    ErrorKind::Schema,
                    format!("{name} {version}: yank_reason without yank"),
                );
            }
            versions.push(VersionEntry {
                version,
                record_sha256: ef.sha256("record_sha256")?,
                yanked,
                yank_reason,
            });
        }
        let owners = parse_authorizations(&format!("{name}: owners"), f.array("owners")?)?;
        if owners.is_empty() && !versions.is_empty() {
            return err(
                ErrorKind::Schema,
                format!("{name}: a version list with releases must name owners"),
            );
        }
        Ok(Self {
            registry_id,
            name,
            generation: f.uint("generation")?,
            expires: f.time("expires")?,
            owners,
            versions,
        })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut m = common(TYPE_INDEX, &self.registry_id);
        m.insert("name".into(), s(self.name.as_str()));
        m.insert("generation".into(), int(self.generation));
        m.insert("expires".into(), s(format_time(self.expires)));
        m.insert("owners".into(), authorizations_value(&self.owners));
        m.insert(
            "versions".into(),
            Value::Array(
                self.versions
                    .iter()
                    .map(|e| {
                        obj([
                            ("version", s(e.version.as_str())),
                            ("record_sha256", s(e.record_sha256.as_str())),
                            ("yanked", Value::Bool(e.yanked)),
                            ("yank_reason", opt(&e.yank_reason)),
                        ])
                    })
                    .collect(),
            ),
        );
        Value::Object(m).to_document_bytes()
    }

    pub fn entry(&self, version: &str) -> Option<&VersionEntry> {
        self.versions.iter().find(|e| e.version == version)
    }
}

// ---------------------------------------------------------------------------
// Release record
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dependency {
    pub registry_id: String,
    pub name: String,
    pub req: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blob {
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProofCounts {
    /// Total proof obligations the publisher generated.
    pub obligations: u64,
    /// Obligations the publisher proved. Never includes trusted exemptions.
    pub proved: u64,
    /// Obligations exempted by FFI or `@unverified` trust, reported separately.
    pub trusted_exemptions: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseRecord {
    pub registry_id: String,
    pub name: String,
    pub version: String,
    pub dependencies: Vec<Dependency>,
    pub archive: Blob,
    pub source_tree_hash: String,
    pub spec_closure_hash: String,
    pub toolchain: String,
    pub verifier_profile: String,
    pub effects: Vec<String>,
    pub ffi: Vec<String>,
    pub unverified: Vec<String>,
    pub proof_counts: ProofCounts,
}

const RELEASE_FIELDS: &[&str] = &[
    "name",
    "version",
    "dependencies",
    "archive",
    "source_tree_hash",
    "spec_closure_hash",
    "proof_manifest",
    "toolchain",
    "verifier_profile",
    "effects",
    "ffi",
    "unverified",
    "proof_counts",
];

fn parse_blob(f: &Fields<'_>) -> Result<Blob> {
    Ok(Blob {
        sha256: f.sha256("sha256")?,
        size: f.uint("size")?,
    })
}

fn blob_value(b: &Blob) -> Value {
    obj([("sha256", s(b.sha256.as_str())), ("size", int(b.size))])
}

/// The longest `ffi` or `unverified` entry a release record may hold.
pub const MAX_SURFACE_NAME_LEN: usize = 256;

/// `ffi` and `unverified` entries name libraries and (module-qualified) symbols: non-empty,
/// at most [`MAX_SURFACE_NAME_LEN`] characters of ASCII `[A-Za-z0-9_.:+-]`. Anything else
/// (control or display-altering characters included) is refused, so record text shown in
/// a review is always plain.
fn surface_names(what: &str, list: &[String]) -> Result<()> {
    for name in list {
        let ok = !name.is_empty()
            && name.len() <= MAX_SURFACE_NAME_LEN
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.:+-".contains(&b));
        if !ok {
            return err(
                ErrorKind::Schema,
                format!(
                    "`{what}` entry {:?} is not a library or symbol name (1 to {MAX_SURFACE_NAME_LEN} characters of A-Z a-z 0-9 _ . : + -)",
                    name.escape_default().to_string()
                ),
            );
        }
    }
    Ok(())
}

fn sorted_unique(what: &str, list: &[String]) -> Result<()> {
    if list.windows(2).all(|w| w[0] < w[1]) {
        Ok(())
    } else {
        err(
            ErrorKind::Schema,
            format!("`{what}` must be sorted and unique"),
        )
    }
}

impl ReleaseRecord {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let v = parse_document(bytes)?;
        let (f, registry_id) = header(&v, TYPE_RELEASE, RELEASE_FIELDS)?;
        let name = f.str("name")?.to_string();
        PackageName::parse(&name)?;
        let version = f.str("version")?.to_string();
        validate_version(&version)?;
        let mut dependencies = Vec::new();
        for d in f.array("dependencies")? {
            let df = Fields::new("dependencies", d)?;
            let dep_registry = df.str("registry_id")?.to_string();
            validate_registry_id(&dep_registry)?;
            if dep_registry != registry_id {
                return err(
                    ErrorKind::Unsupported,
                    format!(
                        "cross-registry dependency on `{dep_registry}` is not supported in protocol v1"
                    ),
                );
            }
            let dep_name = df.str("name")?.to_string();
            PackageName::parse(&dep_name)?;
            let req = df.str("req")?.to_string();
            if trout_check::pkg::VersionReq::parse(&req).is_err() {
                return err(
                    ErrorKind::Schema,
                    format!("dependency `{dep_name}`: invalid requirement `{req}`"),
                );
            }
            dependencies.push(Dependency {
                registry_id: dep_registry,
                name: dep_name,
                req,
            });
        }
        // Records signed while packages could ship proof bundles name the field; it stays
        // required, and only `null` (no bundle) is accepted.
        match f.get("proof_manifest") {
            Some(Value::Null) => {}
            Some(_) => {
                return err(
                    ErrorKind::Schema,
                    "`proof_manifest` must be null: proof bundles are no longer supported",
                );
            }
            None => {
                return err(
                    ErrorKind::Schema,
                    "missing required field `proof_manifest` (must be null)",
                );
            }
        }
        let effects = f.str_list("effects")?;
        for e in &effects {
            if !trout_check::manifest::TroutManifest::is_ambient_effect(e) {
                return err(ErrorKind::Schema, format!("unknown effect `{e}`"));
            }
        }
        let ffi = f.str_list("ffi")?;
        let unverified = f.str_list("unverified")?;
        sorted_unique("effects", &effects)?;
        sorted_unique("ffi", &ffi)?;
        sorted_unique("unverified", &unverified)?;
        surface_names("ffi", &ffi)?;
        surface_names("unverified", &unverified)?;
        if !ffi.is_empty() && !effects.iter().any(|e| e == "FFI") {
            return err(
                ErrorKind::Schema,
                "`ffi` libraries require the `FFI` effect to be declared",
            );
        }
        let pc = f.object("proof_counts")?;
        let proof_counts = ProofCounts {
            obligations: pc.uint("obligations")?,
            proved: pc.uint("proved")?,
            trusted_exemptions: pc.uint("trusted_exemptions")?,
        };
        if proof_counts
            .proved
            .checked_add(proof_counts.trusted_exemptions)
            .is_none_or(|sum| sum > proof_counts.obligations)
        {
            return err(
                ErrorKind::Schema,
                "proof_counts: proved + trusted_exemptions exceeds obligations",
            );
        }
        Ok(Self {
            registry_id,
            name,
            version,
            dependencies,
            archive: parse_blob(&f.object("archive")?)?,
            source_tree_hash: f.prefixed_sha256("source_tree_hash")?,
            spec_closure_hash: f.prefixed_sha256("spec_closure_hash")?,
            toolchain: f.str("toolchain")?.to_string(),
            verifier_profile: f.str("verifier_profile")?.to_string(),
            effects,
            ffi,
            unverified,
            proof_counts,
        })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut m = common(TYPE_RELEASE, &self.registry_id);
        m.insert("name".into(), s(self.name.as_str()));
        m.insert("version".into(), s(self.version.as_str()));
        m.insert(
            "dependencies".into(),
            Value::Array(
                self.dependencies
                    .iter()
                    .map(|d| {
                        obj([
                            ("registry_id", s(d.registry_id.as_str())),
                            ("name", s(d.name.as_str())),
                            ("req", s(d.req.as_str())),
                        ])
                    })
                    .collect(),
            ),
        );
        m.insert("archive".into(), blob_value(&self.archive));
        m.insert("source_tree_hash".into(), s(self.source_tree_hash.as_str()));
        m.insert(
            "spec_closure_hash".into(),
            s(self.spec_closure_hash.as_str()),
        );
        m.insert("proof_manifest".into(), Value::Null);
        m.insert("toolchain".into(), s(self.toolchain.as_str()));
        m.insert("verifier_profile".into(), s(self.verifier_profile.as_str()));
        m.insert("effects".into(), str_array(&self.effects));
        m.insert("ffi".into(), str_array(&self.ffi));
        m.insert("unverified".into(), str_array(&self.unverified));
        m.insert(
            "proof_counts".into(),
            obj([
                ("obligations", int(self.proof_counts.obligations)),
                ("proved", int(self.proof_counts.proved)),
                (
                    "trusted_exemptions",
                    int(self.proof_counts.trusted_exemptions),
                ),
            ]),
        );
        Value::Object(m).to_document_bytes()
    }
}
