//! Persistent client state: highest trusted root, metadata generations, seen releases,
//! accepted owners, verified file copies and per-origin cache validators.

use crate::encoding::{UnixTime, format_time, parse_time};
use crate::error::{ErrorKind, Result, err};
use crate::json::{Value, int, obj, parse_document, s};
use crate::model::{Authorization, Fields, authorizations_value, parse_authorizations};
use crate::transport::{Validators, validate_path};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DocState {
    pub generation: u64,
    /// SHA-256 of the exact bytes accepted at this generation.
    pub sha256: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageState {
    pub doc: DocState,
    /// Every version ever seen, with its release record digest.
    pub versions: BTreeMap<String, String>,
    /// The index-signed owners last accepted for this package (owner continuity). Not
    /// replaced while a root override for the package is in effect.
    pub owners: Vec<Authorization>,
    /// True once this client has seen a root override for the package. Afterwards an
    /// empty `owners` is not an unclaimed name: index owners must still continue it.
    pub override_seen: bool,
    /// Latest Sigstore signing time of any release of this package the client verified.
    pub last_signed_at: Option<UnixTime>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientState {
    pub root_version: u64,
    pub registry: Option<DocState>,
    pub packages: BTreeMap<String, PackageState>,
}

fn doc_value(d: &DocState) -> Value {
    obj([
        ("generation", int(d.generation)),
        ("sha256", s(d.sha256.as_str())),
    ])
}

fn parse_doc(f: &Fields<'_>) -> Result<DocState> {
    Ok(DocState {
        generation: f.uint("generation")?,
        sha256: f.sha256("sha256")?,
    })
}

/// The newer of two accepted states of one signed document. The same generation with
/// different content is equivocation.
fn merge_doc(what: &str, ours: &DocState, theirs: &DocState) -> Result<DocState> {
    if theirs.generation == ours.generation && theirs.sha256 != ours.sha256 {
        return err(
            ErrorKind::Rollback,
            format!(
                "{what}: generation {} was accepted with two different contents",
                ours.generation
            ),
        );
    }
    Ok(if theirs.generation > ours.generation {
        theirs.clone()
    } else {
        ours.clone()
    })
}

/// The remembered owners of two states, keeping every closed window: of two lists where
/// one only closes windows the other leaves open, the closed one. An empty list yields
/// to a non-empty one. Anything else is a conflict.
fn merge_owners(
    name: &str,
    ours: &[Authorization],
    theirs: &[Authorization],
) -> Result<Vec<Authorization>> {
    use crate::root::owners_continue;
    if ours == theirs || theirs.is_empty() || owners_continue(theirs, ours, None) {
        return Ok(ours.to_vec());
    }
    if ours.is_empty() || owners_continue(ours, theirs, None) {
        return Ok(theirs.to_vec());
    }
    err(
        ErrorKind::Tampered,
        format!("`{name}`: two clients accepted conflicting owners"),
    )
}

impl ClientState {
    /// Combines `self` (already accepted) with `other` so that nothing regresses: the
    /// higher root version; the newer `registry.json` and version list generations; the
    /// union of seen versions; owners with every closed window kept; sticky
    /// `override_seen`; the latest `last_signed_at`. The same generation with different
    /// content, a version seen with two digests, or conflicting owners is an error.
    pub fn merge(mut self, other: &ClientState) -> Result<ClientState> {
        self.root_version = self.root_version.max(other.root_version);
        self.registry = match (&self.registry, &other.registry) {
            (Some(a), Some(b)) => Some(merge_doc("registry.json", a, b)?),
            (a, b) => a.clone().or_else(|| b.clone()),
        };
        for (name, theirs) in &other.packages {
            let Some(ours) = self.packages.get_mut(name) else {
                self.packages.insert(name.clone(), theirs.clone());
                continue;
            };
            ours.doc = merge_doc(
                &format!("version list for `{name}`"),
                &ours.doc,
                &theirs.doc,
            )?;
            ours.owners = merge_owners(name, &ours.owners, &theirs.owners)?;
            for (v, sha) in &theirs.versions {
                match ours.versions.get(v) {
                    Some(seen) if seen != sha => {
                        return err(
                            ErrorKind::Tampered,
                            format!("`{name}` {v}: release record seen with two digests"),
                        );
                    }
                    Some(_) => {}
                    None => {
                        ours.versions.insert(v.clone(), sha.clone());
                    }
                }
            }
            ours.override_seen |= theirs.override_seen;
            ours.last_signed_at = ours.last_signed_at.max(theirs.last_signed_at);
        }
        Ok(self)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let packages = self
            .packages
            .iter()
            .map(|(n, p)| {
                (
                    n.clone(),
                    obj([
                        ("doc", doc_value(&p.doc)),
                        (
                            "versions",
                            Value::Object(
                                p.versions
                                    .iter()
                                    .map(|(v, h)| (v.clone(), s(h.as_str())))
                                    .collect(),
                            ),
                        ),
                        ("owners", authorizations_value(&p.owners)),
                        ("override_seen", Value::Bool(p.override_seen)),
                        (
                            "last_signed_at",
                            p.last_signed_at.map_or(Value::Null, |t| s(format_time(t))),
                        ),
                    ]),
                )
            })
            .collect();
        obj([
            ("root_version", int(self.root_version)),
            (
                "registry",
                self.registry.as_ref().map_or(Value::Null, doc_value),
            ),
            ("packages", Value::Object(packages)),
        ])
        .to_document_bytes()
    }

    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let v = parse_document(bytes)?;
        let f = Fields::new("client state", &v)?;
        let registry = match f.get("registry") {
            Some(Value::Null) | None => None,
            Some(r) => Some(parse_doc(&Fields::new("registry", r)?)?),
        };
        let mut packages = BTreeMap::new();
        if let Some(Value::Object(m)) = f.get("packages") {
            for (name, p) in m {
                let pf = Fields::new("package state", p)?;
                let mut versions = BTreeMap::new();
                if let Some(Value::Object(vm)) = pf.get("versions") {
                    for (ver, h) in vm {
                        let Some(h) = h.as_str() else {
                            return err(ErrorKind::State, "client state: bad version digest");
                        };
                        versions.insert(ver.clone(), h.to_string());
                    }
                }
                let owners = match pf.get("owners") {
                    None => Vec::new(),
                    Some(Value::Array(items)) => {
                        parse_authorizations("client state owners", items)?
                    }
                    Some(_) => return err(ErrorKind::State, "client state: bad owners"),
                };
                let override_seen = match pf.get("override_seen") {
                    None => false,
                    Some(Value::Bool(b)) => *b,
                    Some(_) => return err(ErrorKind::State, "client state: bad override_seen"),
                };
                let last_signed_at = match pf.opt_str("last_signed_at")? {
                    None => None,
                    Some(t) => Some(parse_time(t)?),
                };
                packages.insert(
                    name.clone(),
                    PackageState {
                        doc: parse_doc(&pf.object("doc")?)?,
                        versions,
                        owners,
                        override_seen,
                        last_signed_at,
                    },
                );
            }
        }
        Ok(Self {
            root_version: f.uint("root_version")?,
            registry,
            packages,
        })
    }
}

/// On-disk layout of a client state directory for one registry.
#[derive(Debug, Clone)]
pub struct StateDir {
    root: PathBuf,
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let io = |e: std::io::Error| {
        crate::error::RegistryError::new(ErrorKind::State, format!("{}: {e}", path.display()))
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(io)?;
    }
    let tmp = path.with_extension(format!("tmp-{}", crate::lock::unique_name()));
    std::fs::write(&tmp, bytes).map_err(io)?;
    std::fs::rename(&tmp, path).map_err(io)
}

fn origin_key(origin: &str) -> String {
    trout_kernel::sha256_hex(origin.as_bytes())[..16].to_string()
}

impl StateDir {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn path(&self) -> &Path {
        &self.root
    }

    pub fn load(&self) -> Result<ClientState> {
        match std::fs::read(self.root.join("state.json")) {
            Ok(b) => ClientState::parse(&b),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(ClientState::default()),
            Err(e) => err(ErrorKind::State, format!("cannot read client state: {e}")),
        }
    }

    /// Saves `state` merged with the state on disk, under the state lock, and returns the
    /// merged state. Rollback-protection values never decrease, so a client holding an
    /// older view cannot undo what another client accepted. See [`ClientState::merge`].
    pub fn save(&self, state: &ClientState) -> Result<ClientState> {
        let _lock = crate::lock::LockFile::acquire(&self.root.join("state.lock"))?;
        let merged = self.load()?.merge(state)?;
        write_atomic(&self.root.join("state.json"), &merged.to_bytes())?;
        Ok(merged)
    }

    /// The last verified copy of a registry file.
    pub fn read_verified(&self, path: &str) -> Result<Option<Vec<u8>>> {
        validate_path(path)?;
        match std::fs::read(self.root.join("verified").join(path)) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => err(
                ErrorKind::State,
                format!("cannot read cached `{path}`: {e}"),
            ),
        }
    }

    pub fn write_verified(&self, path: &str, bytes: &[u8]) -> Result<()> {
        validate_path(path)?;
        write_atomic(&self.root.join("verified").join(path), bytes)
    }

    fn validators_path(&self, origin: &str, path: &str) -> PathBuf {
        self.root
            .join("validators")
            .join(origin_key(origin))
            .join(format!("{path}.v"))
    }

    pub fn read_validators(&self, origin: &str, path: &str) -> Option<Validators> {
        let text = std::fs::read_to_string(self.validators_path(origin, path)).ok()?;
        let mut lines = text.lines();
        let etag = lines.next().filter(|l| !l.is_empty()).map(str::to_string);
        let last_modified = lines.next().filter(|l| !l.is_empty()).map(str::to_string);
        Some(Validators {
            etag,
            last_modified,
        })
    }

    pub fn write_validators(&self, origin: &str, path: &str, v: &Validators) -> Result<()> {
        validate_path(path)?;
        let text = format!(
            "{}\n{}\n",
            v.etag.as_deref().unwrap_or(""),
            v.last_modified.as_deref().unwrap_or("")
        );
        write_atomic(&self.validators_path(origin, path), text.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_round_trip_and_files() {
        let mut st = ClientState {
            root_version: 3,
            registry: Some(DocState {
                generation: 7,
                sha256: "a".repeat(64),
            }),
            ..Default::default()
        };
        st.packages.insert(
            "trout-http".into(),
            PackageState {
                doc: DocState {
                    generation: 2,
                    sha256: "b".repeat(64),
                },
                versions: [("0.3.0".to_string(), "c".repeat(64))].into(),
                owners: vec![Authorization {
                    kind: crate::model::IdentityKind::Uri,
                    identity: "https://github.com/o/r/.github/workflows/publish.yml@refs/tags/v*"
                        .into(),
                    issuer: "https://token.actions.githubusercontent.com".into(),
                    not_before: 100,
                    not_after: Some(200),
                }],
                override_seen: true,
                last_signed_at: Some(150),
            },
        );
        assert_eq!(ClientState::parse(&st.to_bytes()).unwrap(), st);
        // Older state files without the newer per-package fields load with defaults.
        let old = br#"{"packages":{"p":{"doc":{"generation":1,"sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}},"registry":null,"root_version":1}
"#;
        let p = &ClientState::parse(old).unwrap().packages["p"];
        assert!(p.owners.is_empty() && !p.override_seen && p.last_signed_at.is_none());
        assert!(ClientState::parse(b"{}\n").is_err());

        let dir = std::env::temp_dir().join(format!("trout-reg-state-{}", std::process::id()));
        let sd = StateDir::new(&dir);
        assert_eq!(sd.load().unwrap(), ClientState::default());
        sd.save(&st).unwrap();
        assert_eq!(sd.load().unwrap(), st);
        assert_eq!(sd.path(), dir.as_path());
        assert_eq!(sd.read_verified("registry.json").unwrap(), None);
        sd.write_verified("index/2/ab.json", b"x").unwrap();
        assert_eq!(sd.read_verified("index/2/ab.json").unwrap().unwrap(), b"x");
        assert!(sd.write_verified("../escape", b"x").is_err());
        assert!(sd.read_validators("o", "registry.json").is_none());
        let v = Validators {
            etag: Some("\"e\"".into()),
            last_modified: None,
        };
        sd.write_validators("o", "registry.json", &v).unwrap();
        assert_eq!(sd.read_validators("o", "registry.json").unwrap(), v);
        assert!(sd.read_validators("other", "registry.json").is_none());
        std::fs::write(dir.join("state.json"), b"garbage").unwrap();
        assert!(sd.load().is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn auth(not_after: Option<UnixTime>) -> Authorization {
        Authorization {
            kind: crate::model::IdentityKind::Uri,
            identity: "https://github.com/o/r/.github/workflows/publish.yml@refs/tags/v*".into(),
            issuer: "https://token.actions.githubusercontent.com".into(),
            not_before: 100,
            not_after,
        }
    }

    fn with_pkg(generation: u64, sha: char, owners: Vec<Authorization>) -> ClientState {
        let mut st = ClientState {
            root_version: 1,
            registry: Some(DocState {
                generation: 1,
                sha256: "a".repeat(64),
            }),
            ..Default::default()
        };
        st.packages.insert(
            "p".into(),
            PackageState {
                doc: DocState {
                    generation,
                    sha256: sha.to_string().repeat(64),
                },
                versions: [("1.0.0".to_string(), "c".repeat(64))].into(),
                owners,
                override_seen: false,
                last_signed_at: Some(150),
            },
        );
        st
    }

    fn scratch_state(tag: &str) -> StateDir {
        let dir = std::env::temp_dir().join(format!(
            "trout-state-merge-{tag}-{}",
            crate::lock::unique_name()
        ));
        StateDir::new(dir)
    }

    #[test]
    fn closed_owner_window_survives_an_older_save_at_the_same_generation() {
        let closed = with_pkg(5, 'b', vec![auth(Some(300))]);
        let open = with_pkg(5, 'b', vec![auth(None)]);
        for (first, second) in [(&closed, &open), (&open, &closed)] {
            let sd = scratch_state("owners");
            sd.save(first).unwrap();
            sd.save(second).unwrap();
            assert_eq!(
                sd.load().unwrap().packages["p"].owners,
                vec![auth(Some(300))]
            );
            std::fs::remove_dir_all(sd.path()).unwrap();
        }
        // A newer generation cannot reopen a closed window either.
        let sd = scratch_state("owners-newer");
        sd.save(&closed).unwrap();
        sd.save(&with_pkg(6, 'd', vec![auth(None)])).unwrap();
        let p = &sd.load().unwrap().packages["p"];
        assert_eq!(
            (p.doc.generation, p.owners.clone()),
            (6, vec![auth(Some(300))])
        );
        // Unrelated owner lists conflict.
        let mut other = auth(None);
        other.identity = "https://github.com/x/y/.github/workflows/p.yml@refs/tags/v*".into();
        assert_eq!(
            sd.save(&with_pkg(6, 'd', vec![other])).unwrap_err().kind,
            ErrorKind::Tampered
        );
        std::fs::remove_dir_all(sd.path()).unwrap();
    }

    #[test]
    fn older_save_never_regresses() {
        let sd = scratch_state("monotonic");
        let mut new = with_pkg(7, 'b', vec![auth(None)]);
        new.root_version = 3;
        new.registry = Some(DocState {
            generation: 9,
            sha256: "e".repeat(64),
        });
        let p = new.packages.get_mut("p").unwrap();
        p.versions.insert("1.1.0".into(), "f".repeat(64));
        p.last_signed_at = Some(400);
        p.override_seen = true;
        sd.save(&new).unwrap();
        let merged = sd.save(&with_pkg(2, 'd', vec![auth(None)])).unwrap();
        assert_eq!(merged, new);
        assert_eq!(sd.load().unwrap(), new);
        std::fs::remove_dir_all(sd.path()).unwrap();
    }

    #[test]
    fn same_generation_conflicts_are_errors() {
        let base = with_pkg(5, 'b', vec![auth(None)]);
        let mut registry = base.clone();
        registry.registry.as_mut().unwrap().sha256 = "9".repeat(64);
        let list = with_pkg(5, 'd', vec![auth(None)]);
        let mut seen = base.clone();
        seen.packages
            .get_mut("p")
            .unwrap()
            .versions
            .insert("1.0.0".into(), "9".repeat(64));
        for (other, kind, what) in [
            (&registry, ErrorKind::Rollback, "registry.json"),
            (&list, ErrorKind::Rollback, "version list"),
            (&seen, ErrorKind::Tampered, "two digests"),
        ] {
            let e = base.clone().merge(other).unwrap_err();
            assert_eq!(e.kind, kind, "{e}");
            assert!(e.message.contains(what), "{e}");
            // Saving it is refused and leaves the state on disk as it was.
            let sd = scratch_state("conflict");
            sd.save(&base).unwrap();
            assert_eq!(sd.save(other).unwrap_err().kind, kind);
            assert_eq!(sd.load().unwrap(), base);
            std::fs::remove_dir_all(sd.path()).unwrap();
        }
    }
}
