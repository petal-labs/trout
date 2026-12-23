//! Registry client: resolves packages from static files and verifies every document.

use crate::encoding::{Clock, UnixTime, hex_encode};
use crate::error::{ErrorKind, RegistryError, Result, err};
use crate::model::{
    Authorization, Blob, IndexDoc, RegistryDoc, ReleaseRecord, RootDoc, VersionEntry,
};
use crate::name::{PackageId, PackageName};
use crate::root::{
    check_authorized, check_fresh, owners_continue, root_path, verify_anchor, verify_successor,
};
use crate::sig::{SigFile, verify_threshold};
use crate::sigstore::{SigstoreEvidence, verify_bundle};
use crate::state::{ClientState, DocState, PackageState, StateDir};
use crate::transport::{Fetched, Transport, Validators};
use sha2::{Digest, Sha256};

pub const REGISTRY_PATH: &str = "registry.json";

fn sha256_hex(bytes: &[u8]) -> String {
    hex_encode(&Sha256::digest(bytes))
}

fn sig_path(path: &str) -> String {
    format!("{path}.sig")
}

/// Where a blob can be downloaded. Never part of any identity or lock input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlobLocation {
    /// Relative to the registry base, fetched through the configured origins.
    Relative(String),
    /// An absolute `https://` URL from an index-signed blob route.
    Absolute(String),
}

pub fn blob_rel_path(sha256: &str) -> String {
    format!("sha256/{}/{sha256}", &sha256[..2])
}

/// The values a lockfile may record for a registry package. Contains no URLs, so a
/// hosting move leaves lock inputs byte-identical.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RegistryLockInput {
    pub registry_id: String,
    pub name: String,
    pub version: String,
    pub record_sha256: String,
    pub archive_sha256: String,
}

/// A verified version list for one package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedVersionList {
    pub id: PackageId,
    pub generation: u64,
    pub entries: Vec<VersionEntry>,
    /// Versions revoked by the root (never selectable or installable).
    pub revoked: Vec<String>,
}

impl VerifiedVersionList {
    /// Versions new resolution may select: not yanked and not revoked.
    pub fn selectable(&self) -> Vec<&VersionEntry> {
        self.entries
            .iter()
            .filter(|e| !e.yanked && !self.revoked.contains(&e.version))
            .collect()
    }
}

/// A release record whose signature, publisher authorization and transparency evidence
/// all verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedRelease {
    pub record: ReleaseRecord,
    pub record_sha256: String,
    pub evidence: SigstoreEvidence,
    /// True if the version list marks this release yanked (still valid for locked builds).
    pub yanked: bool,
    /// Root version used for authorization and revocation checks.
    pub root_version: u64,
    /// True when verified offline from cached metadata whose root has expired.
    pub stale_root: bool,
}

impl VerifiedRelease {
    pub fn lock_input(&self) -> RegistryLockInput {
        RegistryLockInput {
            registry_id: self.record.registry_id.clone(),
            name: self.record.name.clone(),
            version: self.record.version.clone(),
            record_sha256: self.record_sha256.clone(),
            archive_sha256: self.record.archive.sha256.clone(),
        }
    }
}

struct FetchedDoc {
    path: String,
    bytes: Vec<u8>,
    origin: Option<(String, Validators)>,
}

/// Client for one registry, configured with a trusted root and ordered origins.
pub struct RegistryClient<C: Clock> {
    root: RootDoc,
    origins: Vec<Box<dyn Transport>>,
    state_dir: StateDir,
    state: ClientState,
    clock: C,
    offline: bool,
    registry: Option<RegistryDoc>,
}

impl<C: Clock> RegistryClient<C> {
    /// Creates a client from a root the caller trusts out of band. Previously verified
    /// newer roots in the state directory are re-verified and adopted.
    pub fn new(
        registry_id: &str,
        anchor_root: &[u8],
        anchor_sig: &[u8],
        origins: Vec<Box<dyn Transport>>,
        state_dir: StateDir,
        clock: C,
    ) -> Result<Self> {
        let mut root = verify_anchor(anchor_root, anchor_sig, registry_id)?;
        let state = state_dir.load()?;
        while root.version < state.root_version {
            let path = root_path(root.version + 1);
            let (Some(b), Some(s)) = (
                state_dir.read_verified(&path)?,
                state_dir.read_verified(&sig_path(&path))?,
            ) else {
                return err(ErrorKind::State, format!("cached root `{path}` is missing"));
            };
            root = verify_successor(&root, &b, &s)?;
        }
        Ok(Self {
            root,
            origins,
            state_dir,
            state,
            clock,
            offline: false,
            registry: None,
        })
    }

    /// In offline mode only previously verified local copies are used, and expiry of
    /// mutable metadata is not enforced. Signatures and rollback checks still apply.
    pub fn set_offline(&mut self, offline: bool) {
        self.offline = offline;
    }

    pub fn root(&self) -> &RootDoc {
        &self.root
    }

    pub fn registry_id(&self) -> &str {
        &self.root.registry_id
    }

    fn now(&self) -> UnixTime {
        self.clock.now()
    }

    fn check_expiry(&self, what: &str, expires: UnixTime) -> Result<()> {
        if !self.offline && self.now() >= expires {
            return err(ErrorKind::Expired, format!("{what} has expired"));
        }
        Ok(())
    }

    /// Fetches a file from the first origin that has it, or from the verified cache
    /// when offline. The result must be verified before `commit`.
    ///
    /// A file is absent if at least one origin answered "not found" and none served it.
    /// Absence is never trusted on its own for security decisions: a withheld newer root
    /// is caught by the signed, expiring `registry.json`, which names the root version
    /// the registry expects (see `refresh_registry`).
    fn fetch(&self, path: &str) -> Result<Option<FetchedDoc>> {
        if self.offline {
            return Ok(self.state_dir.read_verified(path)?.map(|bytes| FetchedDoc {
                path: path.to_string(),
                bytes,
                origin: None,
            }));
        }
        let mut last_err: Option<RegistryError> = None;
        let mut not_found = 0;
        for t in &self.origins {
            let origin = t.origin();
            let cached = self.state_dir.read_validators(&origin, path);
            let cached_ok = cached.is_some() && self.state_dir.read_verified(path)?.is_some();
            match t.get(path, if cached_ok { cached.as_ref() } else { None }) {
                Ok(Fetched::Body { bytes, validators }) => {
                    return Ok(Some(FetchedDoc {
                        path: path.to_string(),
                        bytes,
                        origin: Some((origin, validators)),
                    }));
                }
                Ok(Fetched::NotModified) => {
                    if let Some(bytes) = self.state_dir.read_verified(path)? {
                        return Ok(Some(FetchedDoc {
                            path: path.to_string(),
                            bytes,
                            origin: cached.map(|v| (origin, v)),
                        }));
                    }
                    last_err = Some(RegistryError::new(
                        ErrorKind::State,
                        format!("`{path}`: 304 without a cached copy"),
                    ));
                }
                Ok(Fetched::NotFound) => not_found += 1,
                Err(e) => last_err = Some(e),
            }
        }
        // Absent if at least one origin answered authoritatively; otherwise every origin
        // failed and the file may exist, so report the failure rather than absence.
        match last_err {
            Some(e) if not_found == 0 => Err(e),
            _ => Ok(None),
        }
    }

    fn fetch_required(&self, path: &str) -> Result<FetchedDoc> {
        match self.fetch(path)? {
            Some(d) => Ok(d),
            None => err(
                ErrorKind::NotFound,
                format!("`{path}` not found in registry `{}`", self.root.registry_id),
            ),
        }
    }

    /// Stores verified bytes and the validators of the origin that served them.
    fn commit(&self, doc: &FetchedDoc) -> Result<()> {
        if self.offline {
            return Ok(());
        }
        self.state_dir.write_verified(&doc.path, &doc.bytes)?;
        if let Some((origin, v)) = &doc.origin
            && !v.is_empty()
        {
            self.state_dir.write_validators(origin, &doc.path, v)?;
        }
        Ok(())
    }

    /// Walks the root chain forward as far as the origins publish successors.
    pub fn update_root(&mut self) -> Result<()> {
        if self.offline {
            return Ok(());
        }
        loop {
            let path = root_path(self.root.version + 1);
            let Some(doc) = self.fetch(&path)? else {
                break;
            };
            let sig = self.fetch_required(&sig_path(&path))?;
            let next = verify_successor(&self.root, &doc.bytes, &sig.bytes)?;
            self.commit(&doc)?;
            self.commit(&sig)?;
            self.root = next;
            self.state.root_version = self.root.version;
            self.state_dir.save(&self.state)?;
        }
        check_fresh(&self.root, self.now())
    }

    /// Verifies an index-signed document: signature, generation and equivocation.
    fn check_mutable(
        &self,
        what: &str,
        doc: &FetchedDoc,
        sig: &FetchedDoc,
        generation: u64,
        expires: UnixTime,
        prev: Option<&DocState>,
    ) -> Result<DocState> {
        verify_threshold(
            what,
            &doc.bytes,
            &SigFile::parse(&sig.bytes)?,
            &self.root.index_keys,
        )?;
        let sha = sha256_hex(&doc.bytes);
        if let Some(p) = prev {
            if generation < p.generation {
                return err(
                    ErrorKind::Rollback,
                    format!(
                        "{what}: generation {generation} is older than previously seen {}",
                        p.generation
                    ),
                );
            }
            if generation == p.generation && sha != p.sha256 {
                return err(
                    ErrorKind::Rollback,
                    format!("{what}: generation {generation} changed content"),
                );
            }
        }
        self.check_expiry(what, expires)?;
        Ok(DocState {
            generation,
            sha256: sha,
        })
    }

    /// Fetches and verifies `registry.json`.
    pub fn refresh_registry(&mut self) -> Result<&RegistryDoc> {
        self.update_root()?;
        let doc = self.fetch_required(REGISTRY_PATH)?;
        let sig = self.fetch_required(&sig_path(REGISTRY_PATH))?;
        let reg = RegistryDoc::parse(&doc.bytes)?;
        if reg.registry_id != self.root.registry_id {
            return err(
                ErrorKind::Substitution,
                format!(
                    "registry.json is for `{}`, expected `{}`",
                    reg.registry_id, self.root.registry_id
                ),
            );
        }
        let ds = self.check_mutable(
            "registry.json",
            &doc,
            &sig,
            reg.generation,
            reg.expires,
            self.state.registry.as_ref(),
        )?;
        if reg.root_version > self.root.version {
            return err(
                ErrorKind::Root,
                format!(
                    "registry expects root version {}, but only {} could be verified",
                    reg.root_version, self.root.version
                ),
            );
        }
        self.commit(&doc)?;
        self.commit(&sig)?;
        self.state.registry = Some(ds);
        self.state_dir.save(&self.state)?;
        Ok(self.registry.insert(reg))
    }

    /// Resolves a package's verified version list from metadata alone: no catalog and
    /// no archive downloads.
    pub fn resolve(&mut self, name: &str) -> Result<VerifiedVersionList> {
        self.resolve_index(name).map(|(list, _)| list)
    }

    /// Fetches and verifies a package's version list, enforcing version and owner
    /// continuity, and returns it with the index-signed owners.
    fn resolve_index(&mut self, name: &str) -> Result<(VerifiedVersionList, Vec<Authorization>)> {
        let pname = PackageName::parse(name)?;
        if self.registry.is_none() {
            self.refresh_registry()?;
        }
        let path = pname.index_path();
        let doc = self.fetch_required(&path)?;
        let sig = self.fetch_required(&sig_path(&path))?;
        let idx = IndexDoc::parse(&doc.bytes)?;
        if idx.registry_id != self.root.registry_id || idx.name != pname.as_str() {
            return err(
                ErrorKind::Substitution,
                format!(
                    "version list for `{}/{}` served at `{path}`",
                    idx.registry_id, idx.name
                ),
            );
        }
        let prev = self.state.packages.get(name).cloned();
        let ds = self.check_mutable(
            &format!("version list for `{name}`"),
            &doc,
            &sig,
            idx.generation,
            idx.expires,
            prev.as_ref().map(|p| &p.doc),
        )?;
        let mut versions = prev
            .as_ref()
            .map(|p| p.versions.clone())
            .unwrap_or_default();
        for (v, h) in &versions {
            match idx.entry(v) {
                Some(e) if &e.record_sha256 == h => {}
                Some(_) => {
                    return err(
                        ErrorKind::Tampered,
                        format!("`{name}` {v}: release record digest changed"),
                    );
                }
                None => {
                    return err(
                        ErrorKind::Tampered,
                        format!("`{name}` {v}: previously published version disappeared"),
                    );
                }
            }
        }
        // Owner continuity. While a root override is in effect the index owners are not
        // trusted and never become the remembered baseline. Without one, the index key may
        // only close an open window, forward of every release this client accepted. A
        // client with nothing remembered (and no override seen) accepts the signed owners.
        let overridden = self.root.owners.contains_key(name);
        let (mut owners, mut override_seen, last_signed_at) = prev
            .as_ref()
            .map(|p| (p.owners.clone(), p.override_seen, p.last_signed_at))
            .unwrap_or_default();
        if overridden {
            override_seen = true;
        } else {
            if (!owners.is_empty() || override_seen)
                && !owners_continue(&owners, &idx.owners, last_signed_at)
            {
                return err(
                    ErrorKind::Tampered,
                    format!("`{name}`: owners changed without a root override"),
                );
            }
            owners = idx.owners.clone();
        }
        for e in &idx.versions {
            versions.insert(e.version.clone(), e.record_sha256.clone());
        }
        self.commit(&doc)?;
        self.commit(&sig)?;
        self.state.packages.insert(
            name.to_string(),
            PackageState {
                doc: ds,
                versions,
                owners,
                override_seen,
                last_signed_at,
            },
        );
        self.state_dir.save(&self.state)?;
        let revoked = idx
            .versions
            .iter()
            .filter(|e| {
                self.root
                    .revocation(name, &e.version, &e.record_sha256)
                    .is_some()
            })
            .map(|e| e.version.clone())
            .collect();
        Ok((
            VerifiedVersionList {
                id: PackageId {
                    registry_id: self.root.registry_id.clone(),
                    name: pname,
                },
                generation: idx.generation,
                entries: idx.versions,
                revoked,
            },
            idx.owners,
        ))
    }

    /// Fetches and verifies a release record and its Sigstore bundle.
    fn verify_record(
        &mut self,
        name: &PackageName,
        version: &str,
        expected_sha: &str,
        yanked: bool,
        owners: &[Authorization],
    ) -> Result<VerifiedRelease> {
        let rec_doc = self.fetch_required(&name.release_path(version))?;
        let bundle = self.fetch_required(&name.bundle_path(version))?;
        let sha = sha256_hex(&rec_doc.bytes);
        if sha != expected_sha {
            return err(
                ErrorKind::Digest,
                format!("`{name}` {version}: release record digest mismatch"),
            );
        }
        let record = ReleaseRecord::parse(&rec_doc.bytes)?;
        if record.registry_id != self.root.registry_id
            || record.name != name.as_str()
            || record.version != version
        {
            return err(
                ErrorKind::Substitution,
                format!(
                    "release record is for `{}/{}` {}, expected `{}/{name}` {version}",
                    record.registry_id, record.name, record.version, self.root.registry_id
                ),
            );
        }
        if let Some(r) = self.root.revocation(name.as_str(), version, &sha) {
            return err(
                ErrorKind::Revoked,
                format!("`{name}` {version} was revoked: {}", r.reason),
            );
        }
        let evidence = verify_bundle(&bundle.bytes, &rec_doc.bytes, &self.root.sigstore)?;
        check_authorized(&self.root, name.as_str(), owners, &evidence)?;
        self.commit(&rec_doc)?;
        self.commit(&bundle)?;
        // Remember the latest accepted signing time so later owner-window closures by
        // the index key cannot de-authorize this release.
        if let Some(pkg) = self.state.packages.get_mut(name.as_str())
            && pkg.last_signed_at.is_none_or(|t| evidence.signed_at > t)
        {
            pkg.last_signed_at = Some(evidence.signed_at);
            self.state_dir.save(&self.state)?;
        }
        Ok(VerifiedRelease {
            record,
            record_sha256: sha,
            evidence,
            yanked,
            root_version: self.root.version,
            stale_root: self.offline && self.now() >= self.root.expires,
        })
    }

    /// Verifies one release named by the current version list. Yanked releases verify
    /// (and are flagged); revoked releases are rejected.
    pub fn release(&mut self, name: &str, version: &str) -> Result<VerifiedRelease> {
        let (list, owners) = self.resolve_index(name)?;
        let Some(entry) = list.entries.iter().find(|e| e.version == version) else {
            return err(
                ErrorKind::NotFound,
                format!("`{name}` has no version {version}"),
            );
        };
        self.verify_record(
            &list.id.name,
            version,
            &entry.record_sha256.clone(),
            entry.yanked,
            &owners,
        )
    }

    /// Verifies a release exactly as pinned by a lockfile. The package's version list is
    /// verified only for its owners: the locked version need not be listed and its yank
    /// state is ignored, so yanks do not break locked builds. Works offline from the
    /// verified cache.
    pub fn verify_locked(&mut self, lock: &RegistryLockInput) -> Result<VerifiedRelease> {
        if lock.registry_id != self.root.registry_id {
            return err(
                ErrorKind::Substitution,
                format!(
                    "lock entry is for registry `{}`, client is for `{}`",
                    lock.registry_id, self.root.registry_id
                ),
            );
        }
        // Online, confirm root freshness through the signed, expiring bootstrap, which
        // names the root version the registry expects. A mirror that withholds a newer
        // (revoking) root therefore cannot keep a revoked release verifying.
        if !self.offline {
            self.refresh_registry()?;
        }
        let name = PackageName::parse(&lock.name)?;
        crate::name::validate_version(&lock.version)?;
        let (_, owners) = self.resolve_index(name.as_str())?;
        let rel = self.verify_record(&name, &lock.version, &lock.record_sha256, false, &owners)?;
        if rel.record.archive.sha256 != lock.archive_sha256 {
            return err(
                ErrorKind::Digest,
                format!(
                    "`{name}` {}: archive digest differs from the lockfile",
                    lock.version
                ),
            );
        }
        Ok(rel)
    }

    /// Where to download a blob, using index-signed routes (longest prefix wins).
    pub fn blob_location(&mut self, sha256: &str) -> Result<BlobLocation> {
        if !crate::encoding::is_sha256_hex(sha256) {
            return err(ErrorKind::Schema, format!("invalid blob digest `{sha256}`"));
        }
        if self.registry.is_none() {
            self.refresh_registry()?;
        }
        let rel = blob_rel_path(sha256);
        let routes = self.registry.as_ref().map(|r| &r.blob_routes);
        let best = routes.and_then(|r| {
            r.iter()
                .filter(|(p, _)| p.as_str() == "*" || sha256.starts_with(p.as_str()))
                .max_by_key(|(p, _)| if p.as_str() == "*" { 0 } else { p.len() })
        });
        Ok(match best {
            Some((_, base)) => BlobLocation::Absolute(format!("{base}{rel}")),
            None => BlobLocation::Relative(format!("blobs/{rel}")),
        })
    }

    /// Downloads a blob and checks its size and SHA-256 against the signed record.
    pub fn fetch_blob(&mut self, blob: &Blob) -> Result<Vec<u8>> {
        let loc = self.blob_location(&blob.sha256)?;
        let bytes = match &loc {
            BlobLocation::Relative(p) => self.fetch_required(p)?.bytes,
            BlobLocation::Absolute(url) => {
                let mut got = None;
                for t in &self.origins {
                    if let Ok(Fetched::Body { bytes, .. }) = t.get_url(url) {
                        got = Some(bytes);
                        break;
                    }
                }
                match got {
                    Some(b) => b,
                    None => {
                        return err(ErrorKind::Transport, format!("could not download `{url}`"));
                    }
                }
            }
        };
        if bytes.len() as u64 != blob.size || sha256_hex(&bytes) != blob.sha256 {
            return err(
                ErrorKind::Digest,
                format!(
                    "blob {} does not match its signed digest and size",
                    blob.sha256
                ),
            );
        }
        Ok(bytes)
    }
}
