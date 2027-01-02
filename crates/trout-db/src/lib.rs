//! Incremental content-addressed query engine (`trout-db`) — Spec v0.1 §9.1.
//!
//! Explicitly separates two invalidation graphs:
//! 1. **Proof Graph**: keyed solely on `(spec_closure_hash, own_body_hash, callee_spec_closure_hashes, target_arith, verifier_policy, KERNEL_VERSION)`.
//! 2. **Layout / Specialization / Codegen Graph**: keyed on concrete struct layouts and
//!    body-dependent `! Async` `FutureFrame` sizes so editing an async callee body
//!    rebuilds caller layouts WITHOUT invalidating valid caller proofs!

mod atomic;
pub mod namespace;
pub use atomic::replace as publish_cache_file;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use trout_check::identity::{DeclarationIndex, IndexContext};
use trout_check::{
    AsyncFrameLayout, CheckOptions, CheckOutput, PackagePolicy, ResolvedProject, TargetProfile,
    TaskMemoryBudget, VerifierPolicy, check_workspace_with_policy, compute_spec_lock,
    compute_task_group_budget,
};
use trout_core::{Sha256, sha256_prefixed};
use trout_kernel::{KERNEL_VERSION, ProofStatus, ProofTier};
use trout_syntax::{SourceFile, documents::parse_document, fmt::format_expanded_imports};

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DbMetrics {
    pub proof_cache_hits: usize,
    pub proof_cache_misses: usize,
    pub disk_proof_hits: usize,
    pub disk_proof_writes: usize,
    pub disk_object_hits: usize,
    pub disk_object_misses: usize,
    pub layout_rebuilds: usize,
    pub layout_cache_hits: usize,
}

#[derive(PartialEq, Eq)]
struct ObjectCacheAuthKey([u8; 32]);

impl fmt::Debug for ObjectCacheAuthKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ObjectCacheAuthKey([REDACTED])")
    }
}

impl Drop for ObjectCacheAuthKey {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}

// A loose-file client can link and drop a database without using the identity
// query. Keep destruction of its trees in clients that actually create them.
trait IndexResult<T>: fmt::Debug + Send + Sync {
    fn result(&self) -> Result<&T, &str>;
}

impl<T: fmt::Debug + Send + Sync> IndexResult<T> for Result<T, String> {
    fn result(&self) -> Result<&T, &str> {
        self.as_ref().map_err(String::as_str)
    }
}

#[derive(Debug)]
enum IndexSource {
    Loose(PathBuf),
    Project(Box<dyn IndexResult<IndexContext>>),
}

impl IndexSource {
    fn context(&self) -> Result<std::borrow::Cow<'_, IndexContext>, &str> {
        match self {
            Self::Loose(entry) => Ok(std::borrow::Cow::Owned(IndexContext::loose(entry))),
            Self::Project(ctx) => ctx.result().map(std::borrow::Cow::Borrowed),
        }
    }
}

#[derive(Debug)]
struct ParsedSource {
    text: String,
    ast: SourceFile,
    // Compute the digest on the first cache query against these exact source bytes.
    content_hash: OnceLock<String>,
}

#[derive(Debug, Default)]
pub struct TroutDb {
    index_source: Option<IndexSource>,
    resolutions: trout_check::imports::ResolutionMap,
    namespace: OnceLock<Result<Box<namespace::Namespace>, String>>,
    declaration_index: OnceLock<Box<dyn IndexResult<DeclarationIndex>>>,
    source_roots: BTreeSet<String>,
    parsed: BTreeMap<String, ParsedSource>,
    proof_cache: BTreeMap<String, (ProofStatus, String)>, // proof_key -> (status, obligations)
    // Keep one generation per target and function so switching back is a hit.
    layout_cache: BTreeMap<(&'static str, String), (String, AsyncFrameLayout)>,
    selected_target: Option<TargetProfile>,
    disk_cache_dir: Option<PathBuf>,
    object_cache_auth_key: Option<ObjectCacheAuthKey>,
    pub policy: VerifierPolicy,
    pub trust_modules: Vec<String>,
    pub package_policy: PackagePolicy,
    pub metrics: DbMetrics,
}

impl TroutDb {
    pub fn new() -> Self {
        Self::default()
    }

    /// Select before checking or querying caches. A manifest reload may change
    /// resource limits, but must preserve an explicit client target.
    pub fn set_target(&mut self, target: TargetProfile) {
        self.selected_target = Some(target);
        self.policy.target_arith = target.arithmetic.into();
    }

    fn target_triple(&self) -> &'static str {
        self.selected_target
            .or_else(|| TargetProfile::host().ok())
            .map_or(std::env::consts::ARCH, |t| t.triple)
    }

    /// Enables persistent content-addressed disk caching of verified proofs and compiled objects.
    pub fn with_disk_cache(mut self, dir: impl Into<PathBuf>) -> Self {
        self.disk_cache_dir = Some(dir.into());
        self.object_cache_auth_key = None;
        self
    }

    pub fn set_disk_cache(&mut self, dir: Option<PathBuf>) {
        self.disk_cache_dir = dir;
        self.object_cache_auth_key = None;
    }

    pub fn disk_cache_dir(&self) -> Option<&Path> {
        self.disk_cache_dir.as_deref()
    }

    /// Open a loose CLI project on disk, following imports from all explicit inputs.
    pub fn from_loose_files(entry: &Path, additional: &[String]) -> Result<Self, String> {
        let inputs = trout_check::manifest::discover_loose_files(entry, additional)
            .map_err(|e| e.to_string())?;
        let (units, resolutions) = inputs
            .link_local(entry, "<loose>")
            .map_err(|e| e.to_string())?;
        let mut db = Self::new();
        db.index_source = Some(IndexSource::Loose(entry.to_owned()));
        db.set_resolved_files(units);
        db.resolutions = resolutions;
        Ok(db)
    }

    pub fn set_file(
        &mut self,
        path: impl Into<String>,
        src: impl Into<String>,
    ) -> Result<(), String> {
        self.set_files([(path.into(), src.into())])
    }

    /// Re-link the complete set of source roots before publishing an editor or CLI update.
    pub fn set_files(
        &mut self,
        changes: impl IntoIterator<Item = (String, String)>,
    ) -> Result<(), String> {
        // Preserve the entry before sorting. The CLI already owns a Vec, which the
        // map's bulk collection can reuse once the first path has been recorded.
        let changes: Vec<_> = changes.into_iter().collect();
        let first_path = changes.first().map(|(path, _)| PathBuf::from(path));
        let mut roots: BTreeMap<_, _> = changes.into_iter().collect();
        for path in &self.source_roots {
            roots
                .entry(path.clone())
                .or_insert_with(|| self.parsed[path].text.clone());
        }
        let inputs = roots
            .into_iter()
            .map(|(path, src)| {
                let ast = parse_document(Path::new(&path), &src).map_err(|e| {
                    let at = trout_syntax::location(&path, &src, e.span);
                    format!("{at}: {}", e.message)
                })?;
                Ok((PathBuf::from(path), src, ast))
            })
            .collect::<Result<_, String>>()?;
        let entry = match &self.index_source {
            Some(IndexSource::Loose(path)) => path.as_path(),
            _ => first_path.as_deref().unwrap_or(Path::new("")),
        };
        let (units, imports) =
            trout_check::stdlib::link_local(inputs, entry, "<loose>").map_err(|e| e.to_string())?;
        self.parsed.clear();
        self.source_roots.clear();
        if self.index_source.is_none() {
            self.index_source = first_path.map(IndexSource::Loose);
        }
        self.set_resolved_files(units);
        self.resolutions = imports;
        Ok(())
    }

    pub fn set_resolved_files(&mut self, units: Vec<trout_check::stdlib::SourceUnit>) {
        self.resolutions = Default::default();
        self.declaration_index.take();
        self.namespace.take();
        if self.index_source.is_none() {
            self.index_source = units
                .first()
                .map(|(path, _, _)| IndexSource::Loose(path.clone()));
        }
        for (path, src, ast) in units {
            let key = path.display().to_string();
            let is_external_dep = ast.package_id.as_deref().is_some_and(|p| {
                self.package_policy
                    .packages
                    .get(p)
                    .is_some_and(|dp| dp.is_dependency)
            });
            if !is_external_dep
                && ast
                    .std_module
                    .as_ref()
                    .is_none_or(|name| path != trout_check::stdlib::logical_path(name))
            {
                self.source_roots.insert(key.clone());
            }
            self.parsed.insert(
                key,
                ParsedSource {
                    text: src,
                    ast,
                    content_hash: OnceLock::new(),
                },
            );
        }
    }

    pub fn set_resolved_project(&mut self, proj: ResolvedProject) {
        self.index_source = Some(IndexSource::Project(Box::new(IndexContext::project(&proj))));
        self.policy.rlimit = proj.manifest.rlimit;
        self.trust_modules = proj.manifest.effective_trust_entries();
        self.package_policy = proj.package_policy;
        self.parsed.clear();
        self.source_roots.clear();
        self.set_resolved_files(proj.files);
        self.resolutions = proj.resolutions;
    }

    pub fn query_namespace(
        &self,
        op: &str,
        module: Option<&str>,
        symbol: Option<&str>,
    ) -> Result<trout_core::JsonVal, String> {
        if (module.is_some() && !matches!(op, "surface" | "modules"))
            || (symbol.is_some() && !matches!(op, "declaration" | "references" | "implementations"))
        {
            return Err("Q0401: selector is not valid for this query".into());
        }
        if let Some(d) = self
            .check(Default::default())
            .diagnostics
            .into_iter()
            .find(|d| d.code == "E0150")
        {
            return Err(format!("{}: {}", d.code, d.message));
        }
        self.namespace()?.query(op, module, symbol)
    }

    pub fn namespace(&self) -> Result<&namespace::Namespace, &str> {
        self.namespace
            .get_or_init(|| namespace::Namespace::build(self).map(Box::new))
            .as_deref()
            .map_err(String::as_str)
    }

    /// Original declaration identities for this linked snapshot.
    pub fn declaration_index(&self) -> Result<&DeclarationIndex, &str> {
        self.declaration_index
            .get_or_init(|| {
                let units = self
                    .parsed_entries()
                    .into_iter()
                    .map(|(p, src, ast)| (Path::new(p), src, ast));
                Box::new(match &self.index_source {
                    Some(source) => source
                        .context()
                        .map_err(str::to_owned)
                        .and_then(|ctx| ctx.index_with_resolutions(units, Some(&self.resolutions))),
                    None => Ok(DeclarationIndex::default()),
                })
            })
            .result()
    }

    /// Report symbols are linkage names. Join them to original declarations by
    /// their definition locations while the linked and parsed spans still agree.
    /// Fingerprint the definition ID and the selected declarations in its signature
    /// and body. A missing or ambiguous identity is ineligible for disk reuse.
    pub fn proof_bindings(&self) -> BTreeMap<String, String> {
        let Some(context) = self.index_source.as_ref().and_then(|s| s.context().ok()) else {
            return BTreeMap::new();
        };
        let Ok(index) = self.declaration_index() else {
            return BTreeMap::new();
        };
        self.linked_functions(index, false)
            .into_iter()
            .filter_map(|(symbol, decl)| {
                let decl = decl?;
                let mut h = Sha256::new();
                h.update(b"trout-proof-bindings-v1\0");
                h.update(&decl.id.encode());
                for location in [&decl.signature, &decl.definition] {
                    h.update(&[u8::from(location.is_some())]);
                    if let Some(loc) = location {
                        for r in self.resolutions.references_in(&loc.file, loc.span) {
                            h.update(&r.declaration.declaration_id(&context)?.encode());
                        }
                    }
                }
                Some((symbol, format!("sha256:{}", h.finalize_hex())))
            })
            .collect()
    }

    /// Source owners of definitions and references consumed by code generation.
    pub fn codegen_bindings(
        &self,
    ) -> Result<BTreeMap<String, trout_check::identity::BoundDefinition>, String> {
        let context = self
            .index_source
            .as_ref()
            .ok_or("missing project identity")?
            .context()?;
        let mut out = BTreeMap::new();
        for (symbol, decl) in self.linked_functions(self.declaration_index()?, true) {
            let Some(decl) = decl else { continue };
            let location = decl.definition.as_ref().expect("indexed function body");
            let reads = self
                .resolutions
                .references_in(&location.file, location.span)
                .map(|r| {
                    r.declaration
                        .declaration_id(&context)
                        .ok_or_else(|| format!("missing owner for {}", r.declaration.name))
                })
                .collect::<Result<_, _>>()?;
            out.insert(
                symbol,
                trout_check::identity::BoundDefinition {
                    id: decl.id.clone(),
                    reads,
                },
            );
        }
        Ok(out)
    }

    fn linked_functions<'a>(
        &self,
        index: &'a DeclarationIndex,
        include_unverified: bool,
    ) -> BTreeMap<String, Option<&'a trout_check::identity::Declaration>> {
        use trout_check::identity::Kind;
        use trout_syntax::ast::{ImplMemberKind, TopItemKind};

        let ids: BTreeMap<_, _> = index
            .declarations()
            .iter()
            .filter(|d| d.id.kind == Kind::Function && !d.ambiguous)
            .filter_map(|d| {
                let loc = d.definition.as_ref()?;
                Some(((loc.file.as_ref(), loc.span.start, loc.span.end), d))
            })
            .collect();
        let mut owners = BTreeMap::new();
        for (path, file) in &self.parsed {
            let mut add = |symbol: String, span: trout_syntax::Span| {
                let owner = ids.get(&(Path::new(path), span.start, span.end)).copied();
                owners
                    .entry(symbol)
                    .and_modify(|o| *o = None)
                    .or_insert(owner);
            };
            for item in &file.ast.items {
                if !include_unverified && trout_check::verifier_skips(&item.attrs) {
                    continue;
                }
                match &item.kind {
                    TopItemKind::Fn(f) => add(f.sig.name.clone(), item.span),
                    TopItemKind::Impl(imp) => {
                        for member in &imp.members {
                            if let ImplMemberKind::Fn(f) = &member.kind
                                && (include_unverified
                                    || !trout_check::verifier_skips(&member.attrs))
                            {
                                add(
                                    trout_check::callable_keys::member_symbol(imp, &f.sig.name),
                                    member.span,
                                );
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        owners
    }

    /// Original import owners selected when this snapshot was linked.
    pub fn resolutions(&self) -> &trout_check::imports::ResolutionMap {
        &self.resolutions
    }

    pub fn resolved_imports(&self) -> &trout_check::stdlib::ImportMap {
        self.resolutions.imports()
    }

    pub fn files(&self) -> Vec<SourceFile> {
        self.parsed.values().map(|file| file.ast.clone()).collect()
    }

    /// `path:line:col` of a span in the file at this position in [`Self::files`].
    pub fn location(&self, file: usize, span: trout_syntax::Span) -> Option<String> {
        let (path, file) = self.parsed.iter().nth(file)?;
        Some(trout_syntax::location(path, &file.text, span))
    }

    /// Source files selected by the client, including its manifest modules.
    pub fn root_files(&self) -> impl Iterator<Item = &SourceFile> {
        self.source_roots.iter().map(|path| &self.parsed[path].ast)
    }

    /// Returns `(path_or_uri, raw_source, parsed_ast)` for root source files selected by the client.
    pub fn root_entries(&self) -> Vec<(&str, &str, &SourceFile)> {
        self.source_roots
            .iter()
            .filter_map(|k| {
                let file = self.parsed.get(k)?;
                Some((k.as_str(), file.text.as_str(), &file.ast))
            })
            .collect()
    }

    /// Returns `(path_or_uri, raw_source, parsed_ast)` for every file currently loaded in `TroutDb`.
    pub fn parsed_entries(&self) -> Vec<(&str, &str, &SourceFile)> {
        self.parsed
            .iter()
            .map(|(path, file)| (path.as_str(), file.text.as_str(), &file.ast))
            .collect()
    }

    pub fn check(&self, opts: CheckOptions) -> CheckOutput {
        let files = self.files();
        self.checked(&files, opts)
    }

    /// Check a one-shot database, moving its files into checker order.
    pub fn into_check(mut self, opts: CheckOptions) -> CheckOutput {
        let files: Vec<_> = std::mem::take(&mut self.parsed)
            .into_values()
            .map(|file| file.ast)
            .collect();
        self.checked(&files, opts)
    }

    fn checked(&self, files: &[SourceFile], opts: CheckOptions) -> CheckOutput {
        let mut checked =
            check_workspace_with_policy(files, &self.trust_modules, &self.package_policy, opts);
        if let Some(target) = self.selected_target {
            checked
                .diagnostics
                .extend(trout_check::check_extern_target(files, target));
        }
        self.resolutions.extend_public_surface(&mut checked.surface);
        checked
    }

    /// Computes the Proof Graph key for `fn_symbol`.
    /// Depends ONLY on own body + own spec closure + callee spec closures (NEVER callee bodies!).
    pub fn proof_graph_key(
        &self,
        fn_symbol: &str,
        own_body_canonical: &str,
        callee_specs: &[String],
    ) -> String {
        let files = self.files();
        let lock = compute_spec_lock(&files, &self.trust_modules, &self.policy);
        let mut h = Sha256::new();
        h.update(b"trout-proof-graph-v4\0");
        h.update(KERNEL_VERSION.as_bytes());
        h.update(b"\0");
        h.update(self.policy.target_arith.as_bytes());
        h.update(b"\0");
        h.update(self.policy.canonical_str().as_bytes());
        h.update(b"\0");
        for trusted in &lock.trust_modules {
            h.update(b"trust\0");
            h.update(trusted.as_bytes());
            h.update(b"\0");
        }
        if let Some(binding) = self.proof_bindings().get(fn_symbol) {
            h.update(b"declaration\0");
            h.update(binding.as_bytes());
        } else {
            // A client can query a synthetic symbol. Keep it in a separate
            // namespace and scope it to this complete workspace snapshot.
            h.update(b"snapshot\0");
            h.update(self.workspace_fingerprint().as_bytes());
            h.update(fn_symbol.as_bytes());
        }
        h.update(b"\0");
        h.update(own_body_canonical.as_bytes());
        h.update(b"\0");
        for (name, hash) in lock
            .spec_closures
            .iter()
            .filter(|(n, _)| n.starts_with("std::"))
        {
            h.update(name.as_bytes());
            h.update(hash.as_bytes());
        }
        for cs in callee_specs.iter().collect::<BTreeSet<_>>() {
            h.update(cs.as_bytes());
            h.update(b"\0");
            if let Some(hash) = lock.spec_closures.get(cs) {
                h.update(hash.as_bytes());
            }
            h.update(b"\0");
        }
        format!("sha256:{}", h.finalize_hex())
    }

    /// Memoized proof query using the Proof Graph (in-memory + optional tamper-checked disk cache).
    pub fn query_proof<F>(
        &mut self,
        fn_symbol: &str,
        own_body_canonical: &str,
        callee_specs: &[String],
        compute: F,
    ) -> ProofStatus
    where
        F: FnOnce() -> ProofStatus,
    {
        let key = self.proof_graph_key(fn_symbol, own_body_canonical, callee_specs);
        if let Some((cached, _)) = self.proof_cache.get(&key) {
            self.metrics.proof_cache_hits += 1;
            return cached.clone();
        }
        if let Some((disk_status, obligations)) = self.load_disk_proof(&key) {
            self.metrics.proof_cache_hits += 1;
            self.metrics.disk_proof_hits += 1;
            self.proof_cache
                .insert(key, (disk_status.clone(), obligations));
            return disk_status;
        }
        self.metrics.proof_cache_misses += 1;
        let status = compute();
        if status.is_proven() && self.store_disk_proof(&key, &status, "") {
            self.metrics.disk_proof_writes += 1;
        }
        self.proof_cache
            .insert(key, (status.clone(), String::new()));
        status
    }

    /// Computes a deterministic content-addressed key for caching a compiled native object.
    pub fn object_cache_key(&self, backend: &str, lto_mode: &str, mir_fingerprint: &str) -> String {
        self.object_key_for_triple(self.target_triple(), backend, lto_mode, mir_fingerprint)
    }

    fn object_key_for_triple(
        &self,
        triple: &str,
        backend: &str,
        lto_mode: &str,
        mir_fingerprint: &str,
    ) -> String {
        let mut h = Sha256::new();
        // v6: owner-qualified call targets and structurally framed specializations.
        h.update(b"trout-object-cache-v6\0");
        h.update(KERNEL_VERSION.as_bytes());
        h.update(b"\0");
        h.update(triple.as_bytes());
        h.update(b"\0");
        h.update(backend.as_bytes());
        h.update(b"\0");
        h.update(lto_mode.as_bytes());
        h.update(b"\0");
        h.update(mir_fingerprint.as_bytes());
        format!("sha256:{}", h.finalize_hex())
    }

    /// Queries or computes a content-addressed compiled native object (`.o` or ThinLTO bitcode).
    /// Authenticates disk entries with a private per-user key before accepting compiler output.
    pub fn query_object<E, F>(
        &mut self,
        backend: &str,
        lto_mode: &str,
        mir_fingerprint: &str,
        compute: F,
    ) -> Result<(Vec<u8>, bool), E>
    where
        F: FnOnce() -> Result<Vec<u8>, E>,
    {
        let key = self.object_cache_key(backend, lto_mode, mir_fingerprint);
        self.cached_object(key, compute)
    }

    pub fn query_object_for_target<E>(
        &mut self,
        target: TargetProfile,
        backend: &str,
        lto_mode: &str,
        mir_fingerprint: &str,
        compute: impl FnOnce() -> Result<Vec<u8>, E>,
    ) -> Result<(Vec<u8>, bool), E> {
        let key = self.object_key_for_triple(target.triple, backend, lto_mode, mir_fingerprint);
        self.cached_object(key, compute)
    }

    fn cached_object<E>(
        &mut self,
        key: String,
        compute: impl FnOnce() -> Result<Vec<u8>, E>,
    ) -> Result<(Vec<u8>, bool), E> {
        if self.object_cache_auth_key.is_none() {
            self.object_cache_auth_key = self
                .disk_cache_dir
                .as_deref()
                .and_then(|dir| load_or_create_object_cache_auth_key(dir).ok());
        }
        if let Some(bytes) = self.load_disk_object(&key) {
            self.metrics.disk_object_hits += 1;
            return Ok((bytes, true));
        }
        self.metrics.disk_object_misses += 1;
        let bytes = compute()?;
        let _ = self.store_disk_object(&key, &bytes);
        Ok((bytes, false))
    }

    /// Computes a deterministic SHA-256 fingerprint over all loaded sources, trust modules, and policy
    /// suitable for workspace-level verification or build artifact caching.
    pub fn workspace_fingerprint(&self) -> String {
        let mut h = Sha256::new();
        h.update(b"trout-workspace-v4\0");
        h.update(KERNEL_VERSION.as_bytes());
        h.update(b"\0");
        h.update(self.policy.canonical_str().as_bytes());
        h.update(b"\0");
        for tm in &self.trust_modules {
            h.update(tm.as_bytes());
            h.update(b"\0");
        }
        // Source bytes plus file owners and the direct package slots determine all
        // bindings, even for a qualified reference written without a use declaration.
        for (package, alias, target) in self.resolutions.dependency_aliases() {
            for field in [package, alias, target] {
                h.update(field.as_bytes());
                h.update(b"\0");
            }
        }
        let module_ids: BTreeMap<_, _> = self
            .declaration_index()
            .ok()
            .into_iter()
            .flat_map(|i| i.modules())
            .flat_map(|(id, paths)| paths.iter().map(move |p| (p.as_ref(), id)))
            .collect();
        for (path, file) in &self.parsed {
            let src_hash = file
                .content_hash
                .get_or_init(|| sha256_prefixed(file.text.as_bytes()));
            if let Some(id) = module_ids.get(Path::new(path)) {
                h.update(b"module\0");
                h.update(&id.encode());
                h.update(&[
                    u8::from(path.ends_with(".spec.tr")),
                    u8::from(file.ast.bundled_std),
                ]);
            } else {
                h.update(b"path\0");
                h.update(path.as_bytes());
            }
            h.update(b"=");
            h.update(src_hash.as_bytes());
            if let Some(owner) = self.resolutions.module(Path::new(path)) {
                h.update(b"\0");
                h.update(owner.as_bytes());
            }
            h.update(b"\0");
        }
        format!("sha256:{}", h.finalize_hex())
    }

    /// Loads a cached `Proven` verdict for `(symbol, spec_closure_hash, workspace_fingerprint)`
    /// if present and authentic, with the obligations text it was stored with.
    pub fn load_cached_verified_symbol(
        &mut self,
        symbol: &str,
        spec_closure_hash: &str,
        workspace_fp: &str,
    ) -> Option<(ProofStatus, String)> {
        self.replay_cached_verified_symbol(symbol, spec_closure_hash, workspace_fp, |text| {
            Some(text.to_owned())
        })
    }

    /// Count a hit only after the caller has validated the recorded dependency
    /// reads and decoded the obligations for the current verification.
    pub fn replay_cached_verified_symbol<T>(
        &mut self,
        symbol: &str,
        spec_closure_hash: &str,
        input_hash: &str,
        replay: impl FnOnce(&str) -> Option<T>,
    ) -> Option<(ProofStatus, T)> {
        let key = self.symbol_disk_key(symbol, spec_closure_hash, input_hash);
        if let Some((status, text)) = self.proof_cache.get(&key) {
            let value = replay(text)?;
            self.metrics.proof_cache_hits += 1;
            return Some((status.clone(), value));
        }
        let entry = self.load_disk_proof(&key)?;
        let value = replay(&entry.1)?;
        let status = entry.0.clone();
        self.proof_cache.insert(key, entry);
        self.metrics.proof_cache_hits += 1;
        self.metrics.disk_proof_hits += 1;
        Some((status, value))
    }

    /// Persists a verified `ProofStatus::Proven` verdict for `(symbol, spec_closure_hash,
    /// workspace_fingerprint)` with its `obligations` text, which the cache keeps verbatim.
    pub fn store_cached_verified_symbol(
        &mut self,
        symbol: &str,
        spec_closure_hash: &str,
        workspace_fp: &str,
        status: &ProofStatus,
        obligations: &str,
    ) {
        if !status.is_proven() {
            return;
        }
        let key = self.symbol_disk_key(symbol, spec_closure_hash, workspace_fp);
        self.metrics.proof_cache_misses += 1;
        if self.store_disk_proof(&key, status, obligations) {
            self.metrics.disk_proof_writes += 1;
        }
        self.proof_cache
            .insert(key, (status.clone(), obligations.to_string()));
    }

    fn symbol_disk_key(&self, symbol: &str, spec_closure_hash: &str, workspace_fp: &str) -> String {
        let mut h = Sha256::new();
        // v2 verdicts could omit preconditions on non-generic calls; v3 verdicts could
        // verify a spec impl against its own signature or a test member as a callee. Two
        // branches then each moved to v5 for their own reason: #33 because v4 keyed two
        // impls of one spec for different types under one symbol, and main (#76) because
        // v4 verdicts could miss static, callback and pool preconditions. A v5 entry may
        // carry either fix's flaw, and spec-impl members are now named `Type::Spec::name`,
        // so v6 reuses no v5 verdict. v7: the verifier now resolves bare names and partial
        // paths through the resolver it shares with the checker and lowering, so a v6
        // verdict may have lent a callee contract that no longer applies. v8: an entry keeps
        // its obligations with their evidence, and a symbol with a bundle-proven obligation
        // is never stored; a v7 entry has no obligations and may hold a bundled verdict.
        // v9: Tier 1 is gone, so an entry's obligations carry no evidence column and only
        // Tier 0 verdicts are stored. v10 binds the policy directly, even if
        // a caller supplies a workspace fingerprint from a different target.
        // v11 binds CLI verdicts to the encoded declaration ID in the resolved snapshot.
        // v15 binds unqualified values within their lexical module or impl.
        // v17 covers method contracts and skipped code, which change the obligations of a body.
        // v18 covers `dec` on functions.
        h.update(b"trout-sym-proof-v18\0");
        for trusted in &self.trust_modules {
            h.update(trusted.as_bytes());
            h.update(b"\0");
        }
        h.update(b"\0");
        h.update(KERNEL_VERSION.as_bytes());
        h.update(b"\0");
        h.update(self.policy.canonical_str().as_bytes());
        h.update(b"\0");
        h.update(symbol.as_bytes());
        h.update(b"\0");
        h.update(spec_closure_hash.as_bytes());
        h.update(b"\0");
        h.update(workspace_fp.as_bytes());
        format!("sha256:{}", h.finalize_hex())
    }

    fn proof_entry_mac(
        key: &str,
        tier: &str,
        cert_hash: &str,
        cache_key: &str,
        obligations_hex: &str,
    ) -> String {
        Self::proof_entry_mac_tagged(
            b"trout-proof-entry-mac-v3\0",
            key,
            tier,
            cert_hash,
            cache_key,
            obligations_hex,
        )
    }

    // v3: an entry may carry no certificate (`tier=none`, `cert_hash=-`, `cache_key=-`);
    // v2 entries could only hold a certificate, so they are never accepted.
    fn proof_entry_mac_tagged(
        tag: &[u8],
        key: &str,
        tier: &str,
        cert_hash: &str,
        cache_key: &str,
        obligations_hex: &str,
    ) -> String {
        let mut h = Sha256::new();
        h.update(tag);
        h.update(KERNEL_VERSION.as_bytes());
        h.update(b"\0");
        h.update(key.as_bytes());
        h.update(b"\0");
        h.update(tier.as_bytes());
        h.update(b"\0");
        h.update(cert_hash.as_bytes());
        h.update(b"\0");
        h.update(cache_key.as_bytes());
        h.update(b"\0");
        h.update(obligations_hex.as_bytes());
        format!("sha256:{}", h.finalize_hex())
    }

    /// Reads an authentic disk proof entry: its verdict and obligations text.
    fn load_disk_proof(&self, key: &str) -> Option<(ProofStatus, String)> {
        let dir = self.disk_cache_dir.as_ref()?;
        let hex = key.strip_prefix("sha256:").unwrap_or(key);
        let path = dir.join("proofs").join(format!("{hex}.proof"));
        let text = fs::read_to_string(path).ok()?;

        let mut kernel = None;
        let mut tier_str = None;
        let mut cert_hash = None;
        let mut cache_key = None;
        let mut mac = None;
        let mut obligations = None;
        for line in text.lines() {
            if let Some((k, v)) = line.split_once('=') {
                match k.trim() {
                    "kernel_version" => kernel = Some(v.trim().to_string()),
                    "tier" => tier_str = Some(v.trim().to_string()),
                    "cert_hash" => cert_hash = Some(v.trim().to_string()),
                    "cache_key" => cache_key = Some(v.trim().to_string()),
                    "entry_mac" => mac = Some(v.trim().to_string()),
                    "obligations" => obligations = Some(v.trim().to_string()),
                    _ => {}
                }
            }
        }
        if kernel.as_deref() != Some(KERNEL_VERSION) {
            return None;
        }
        let tier_s = tier_str?;
        let cert_h = cert_hash?;
        let ck = cache_key?;
        let obligations_hex = obligations?;
        let expected_mac = Self::proof_entry_mac(key, &tier_s, &cert_h, &ck, &obligations_hex);
        if mac.as_deref() != Some(expected_mac.as_str()) {
            return None;
        }
        let obligations = String::from_utf8(decode_hex(&obligations_hex)?).ok()?;
        let status = match (tier_s.as_str(), cert_h.as_str(), ck.as_str()) {
            ("none", "-", "-") => ProofStatus::proven_without_certificate(),
            ("tier0_builtin", h, k) if h != "-" && k != "-" => {
                ProofStatus::proven(h, ProofTier::Tier0Builtin, k)
            }
            _ => return None,
        };
        Some((status, obligations))
    }

    fn store_disk_proof(&self, key: &str, status: &ProofStatus, obligations: &str) -> bool {
        let Some(dir) = self.disk_cache_dir.as_ref() else {
            return false;
        };
        let ProofStatus::Proven { cert } = status else {
            return false;
        };
        let (tier, cert_hash, cache_key) = match cert {
            Some(c) => (c.tier.as_str(), c.hash.as_str(), c.cache_key.as_str()),
            None => ("none", "-", "-"),
        };
        let proofs_dir = dir.join("proofs");
        if fs::create_dir_all(&proofs_dir).is_err() {
            return false;
        }
        let hex = key.strip_prefix("sha256:").unwrap_or(key);
        let obligations_hex = encode_hex(obligations.as_bytes());
        let mac = Self::proof_entry_mac(key, tier, cert_hash, cache_key, &obligations_hex);
        let body = format!(
            "kernel_version={KERNEL_VERSION}\n\
             tier={tier}\n\
             cert_hash={cert_hash}\n\
             cache_key={cache_key}\n\
             obligations={obligations_hex}\n\
             entry_mac={mac}\n",
        );
        let final_path = proofs_dir.join(format!("{hex}.proof"));
        atomic::replace(&final_path, body.as_bytes()).is_ok()
    }

    fn object_entry_mac(&self, key: &str, bytes: &[u8]) -> Option<String> {
        let auth_key = self.object_cache_auth_key.as_ref()?;
        let mac = hmac_sha256(
            auth_key,
            &[
                b"trout-object-entry-mac-v2\0",
                KERNEL_VERSION.as_bytes(),
                b"\0",
                key.as_bytes(),
                b"\0",
                bytes,
            ],
        );
        Some(format!("sha256:{}", encode_hex(&mac)))
    }

    fn load_disk_object(&self, key: &str) -> Option<Vec<u8>> {
        let dir = self.disk_cache_dir.as_ref()?;
        let hex = key.strip_prefix("sha256:").unwrap_or(key);
        let obj_dir = dir.join("objects");
        let mac_text = fs::read_to_string(obj_dir.join(format!("{hex}.mac"))).ok()?;
        let blob = mac_text.trim().strip_prefix("sha256:")?;
        if blob.len() != 64 || !blob.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let bytes = fs::read(obj_dir.join(format!("{blob}.o"))).ok()?;
        let expected = self.object_entry_mac(key, &bytes)?;
        if constant_time_eq(mac_text.trim().as_bytes(), expected.as_bytes()) {
            Some(bytes)
        } else {
            None
        }
    }

    fn store_disk_object(&self, key: &str, bytes: &[u8]) -> bool {
        let Some(dir) = self.disk_cache_dir.as_ref() else {
            return false;
        };
        let obj_dir = dir.join("objects");
        if fs::create_dir_all(&obj_dir).is_err() {
            return false;
        }
        let hex = key.strip_prefix("sha256:").unwrap_or(key);
        let Some(mac) = self.object_entry_mac(key, bytes) else {
            return false;
        };
        // Publish the immutable content first, then switch the index in a single rename.
        // Concurrent writers cannot pair one writer's bytes with another writer's metadata.
        let blob = mac
            .strip_prefix("sha256:")
            .expect("object_entry_mac format");
        atomic::replace(&obj_dir.join(format!("{blob}.o")), bytes).is_ok()
            && atomic::replace(&obj_dir.join(format!("{hex}.mac")), mac.as_bytes()).is_ok()
    }

    /// Queries the Layout / Codegen Graph for an `! Async` function's `FutureFrame` layout.
    /// Automatically invalidates and rebuilds whenever own body OR any callee's `FutureFrame` changes!
    pub fn query_async_frame_layout(&mut self, fn_name: &str) -> Option<AsyncFrameLayout> {
        let out = self.check(CheckOptions {
            strict_verify: false,
        });
        let computed = out.async_frames.get(fn_name)?.clone();
        let triple = self.target_triple();
        let key = (triple, fn_name.to_owned());
        let dep_hash = {
            let mut h = Sha256::new();
            // v3: includes target triple, child StackPool::fixed frame bytes, and frame alignment (#233).
            h.update(b"trout-layout-graph-v3\0");
            h.update(triple.as_bytes());
            h.update(b"\0");
            h.update(self.policy.target_arith.as_bytes());
            h.update(b"\0");
            h.update(fn_name.as_bytes());
            h.update(b"\0");
            h.update(&computed.total_size.to_le_bytes());
            h.update(&computed.child_pool_bytes.to_le_bytes());
            h.update(&computed.align.to_le_bytes());
            for (k, sz) in &computed.captured_locals {
                h.update(k.as_bytes());
                h.update(&sz.to_le_bytes());
            }
            // Include formatted files so body layout diffs are captured cleanly
            for (path, file) in &self.parsed {
                h.update(path.as_bytes());
                h.update(format_expanded_imports(&file.ast).as_bytes());
            }
            format!("sha256:{}", h.finalize_hex())
        };

        if let Some((old_hash, old_layout)) = self.layout_cache.get(&key)
            && old_hash == &dep_hash
            && old_layout == &computed
        {
            self.metrics.layout_cache_hits += 1;
            return Some(old_layout.clone());
        }

        self.metrics.layout_rebuilds += 1;
        self.layout_cache.insert(key, (dep_hash, computed.clone()));
        Some(computed)
    }

    /// Queries the overflow-checked per-task and group memory budget for a dynamic `TaskGroup`
    /// executing `fn_name` at `capacity` slots on the currently selected `TargetProfile`.
    pub fn query_task_group_budget(
        &mut self,
        fn_name: &str,
        capacity: u64,
    ) -> Option<TaskMemoryBudget> {
        let frame = self.query_async_frame_layout(fn_name)?;
        let target = self
            .selected_target
            .or_else(|| TargetProfile::host().ok())
            .unwrap_or(TargetProfile::LINUX_X64);
        compute_task_group_budget(&frame, capacity, target)
    }
}

fn object_cache_auth_root() -> io::Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|path| !path.is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "user home is unavailable"))?;
    Ok(PathBuf::from(home).join(".trout").join("object-cache-keys"))
}

fn load_or_create_object_cache_auth_key(cache_dir: &Path) -> io::Result<ObjectCacheAuthKey> {
    load_or_create_object_cache_auth_key_in(cache_dir, &object_cache_auth_root()?)
}

fn load_or_create_object_cache_auth_key_in(
    cache_dir: &Path,
    auth_root: &Path,
) -> io::Result<ObjectCacheAuthKey> {
    fs::create_dir_all(cache_dir)?;
    let mut auth_builder = fs::DirBuilder::new();
    auth_builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        auth_builder.mode(0o700);
    }
    auth_builder.create(auth_root)?;

    let cache_dir = fs::canonicalize(cache_dir)?;
    let auth_root = fs::canonicalize(auth_root)?;
    if auth_root.starts_with(&cache_dir) || cache_dir.starts_with(&auth_root) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "object cache and authentication directory must not overlap",
        ));
    }
    let auth_meta = fs::metadata(&auth_root)?;
    if !auth_meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "object cache authentication path is not a directory",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if auth_meta.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "object cache authentication directory is accessible by group or others",
            ));
        }
    }

    let mut identity = Sha256::new();
    identity.update(b"trout-object-cache-auth-path-v1\0");
    identity.update(cache_dir.as_os_str().as_encoded_bytes());
    let key_path = auth_root.join(format!("{}.key", identity.finalize_hex()));
    match read_object_cache_auth_key(&key_path) {
        Ok(key) => return Ok(key),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    let mut key = [0u8; 32];
    getrandom::fill(&mut key)
        .map_err(|error| io::Error::other(format!("cannot obtain object cache key: {error}")))?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    match options.open(&key_path) {
        Ok(mut file) => {
            if let Err(error) = file.write_all(&key).and_then(|()| file.sync_all()) {
                drop(file);
                let _ = fs::remove_file(&key_path);
                key.fill(0);
                return Err(error);
            }
            Ok(ObjectCacheAuthKey(key))
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            key.fill(0);
            read_object_cache_auth_key(&key_path)
        }
        Err(error) => {
            key.fill(0);
            Err(error)
        }
    }
}

fn read_object_cache_auth_key(path: &Path) -> io::Result<ObjectCacheAuthKey> {
    let mut file = fs::File::open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() != 32 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "object cache authentication key is not a 32-byte regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "object cache authentication key is accessible by group or others",
            ));
        }
    }
    let mut key = [0u8; 32];
    file.read_exact(&mut key)?;
    let mut trailing = [0u8; 1];
    if file.read(&mut trailing)? != 0 {
        key.fill(0);
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "object cache authentication key has trailing data",
        ));
    }
    Ok(ObjectCacheAuthKey(key))
}

fn hmac_sha256(key: &ObjectCacheAuthKey, chunks: &[&[u8]]) -> [u8; 32] {
    let mut inner_pad = [0x36; 64];
    let mut outer_pad = [0x5c; 64];
    for (index, byte) in key.0.iter().enumerate() {
        inner_pad[index] ^= *byte;
        outer_pad[index] ^= *byte;
    }
    let mut inner = Sha256::new();
    inner.update(&inner_pad);
    for chunk in chunks {
        inner.update(chunk);
    }
    let inner_hash = inner.finalize();
    inner_pad.fill(0);

    let mut outer = Sha256::new();
    outer.update(&outer_pad);
    outer.update(&inner_hash);
    outer_pad.fill(0);
    outer.finalize()
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0u8, |difference, (left, right)| {
            difference | (*left ^ *right)
        })
        == 0
}

fn encode_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn decode_hex(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use trout_kernel::ProofTier;

    const TEST_OBJECT_CACHE_AUTH_KEY: [u8; 32] = [0x5a; 32];

    fn object_cache_db(cache_dir: &Path) -> TroutDb {
        let mut db = TroutDb::new().with_disk_cache(cache_dir);
        db.object_cache_auth_key = Some(ObjectCacheAuthKey(TEST_OBJECT_CACHE_AUTH_KEY));
        db
    }

    #[test]
    fn windows_target_switch_partitions_proofs_frames_and_objects() {
        let dir = std::env::temp_dir().join(format!("trout target cache {}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let mut db = object_cache_db(&dir);
        let src = "pub fn read(x: u64) -> u64 ! Async { let r: u64 = ping(x).await r }";
        db.set_file("read.tr", src).unwrap();
        let linux = TargetProfile::LINUX_X64;
        let windows = TargetProfile::WINDOWS_X64;
        for (target, hit) in [
            (linux, false),
            (linux, true),
            (windows, false),
            (windows, true),
            (linux, true),
        ] {
            db.set_target(target);
            let status = db.query_proof("read", src, &[], || {
                assert!(!hit);
                ProofStatus::proven("proof", ProofTier::Tier0Builtin, target.arithmetic)
            });
            assert_eq!(status.cert().unwrap().cache_key, target.arithmetic);
            let previous = db.metrics.layout_cache_hits;
            let start = std::time::Instant::now();
            db.query_async_frame_layout("read").unwrap();
            eprintln!("{} layout hit={hit} {:?}", target.triple, start.elapsed());
            assert_eq!(db.metrics.layout_cache_hits - previous, usize::from(hit));
            let (bytes, cached) = db
                .query_object::<(), _>("llvm", "off", "same-mir", || {
                    Ok(target.triple.as_bytes().to_vec())
                })
                .unwrap();
            assert_eq!(cached, hit);
            assert_eq!(bytes, target.triple.as_bytes());
        }
        assert_eq!(
            (db.metrics.proof_cache_misses, db.metrics.proof_cache_hits),
            (2, 3)
        );
        assert_eq!(
            (db.metrics.layout_rebuilds, db.metrics.layout_cache_hits),
            (2, 3)
        );
        assert_eq!(
            (db.metrics.disk_object_misses, db.metrics.disk_object_hits),
            (2, 3)
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn symbol_disk_key_binds_v15_and_trust_modules() {
        let mut h = Sha256::new();
        h.update(b"trout-sym-proof-v18\0trusted\0\0");
        h.update(KERNEL_VERSION.as_bytes());
        let mut db = TroutDb::new();
        db.trust_modules = vec!["trusted".into()];
        h.update(b"\0");
        h.update(db.policy.canonical_str().as_bytes());
        h.update(b"\0sym\0spec\0ws");
        assert_eq!(
            db.symbol_disk_key("sym", "spec", "ws"),
            format!("sha256:{}", h.finalize_hex())
        );
    }

    #[test]
    fn source_digests_follow_the_published_snapshot() {
        let mut db = TroutDb::new();
        let path = "a.tr";
        let original = "fn a() {}";
        db.set_file(path, original).unwrap();
        db.check(CheckOptions::default());
        assert!(db.parsed[path].content_hash.get().is_none());
        let first = db.workspace_fingerprint();
        assert_eq!(
            db.parsed[path].content_hash.get(),
            Some(&sha256_prefixed(original.as_bytes()))
        );
        assert!(db.set_file(path, "fn {").is_err());
        assert_eq!(db.workspace_fingerprint(), first);

        db.set_file(path, "fn a() {} // edited").unwrap();
        assert!(db.parsed[path].content_hash.get().is_none());
        assert_ne!(db.workspace_fingerprint(), first);
        db.set_file(path, original).unwrap();
        assert_eq!(db.workspace_fingerprint(), first);
    }

    #[test]
    fn editing_virtual_files_relinks_the_prelude_and_preserves_other_roots() {
        let mut db = TroutDb::new();
        let path = "file:///editor/value.tr";
        db.set_file("file:///editor/other.tr", "fn other() {}")
            .unwrap();
        db.set_file(path, "fn number() -> Option[i64] { i64::parse(\"1\") }")
            .unwrap();
        assert!(
            db.files()
                .iter()
                .any(|f| f.std_module.as_deref() == Some("std::fmt"))
        );
        assert!(db.set_file(path, "use std::missing\nfn bad() {}").is_err());
        assert!(
            db.files()
                .iter()
                .any(|f| f.std_module.as_deref() == Some("std::fmt"))
        );
        db.set_file(path, "fn number() -> i64 { 1 }").unwrap();
        assert_eq!(db.parsed_entries().len(), 2);
    }

    /// Verifies Codex review §Incremental builds:
    /// Keeping an extra value live across an `.await` in an async callee MUST rebuild the
    /// caller's `FutureFrame` layout while keeping the caller's cached proof 100% valid!
    #[test]
    fn async_callee_body_edit_rebuilds_caller_layout_without_invalidating_caller_proof() {
        let mut db = TroutDb::new();
        let spec_src = r#"
            pub(package) spec net.svc {
                pub fn child_op(x: u64) -> u64 ! Async
                  ens ret >= x
            }
        "#;
        let callee_v1 = r#"
            impl net.svc {
                pub fn child_op(x: u64) -> u64 ! Async {
                    let y: u64 = ping(x).await
                    y
                }
            }
        "#;
        let caller_src = r#"use svc
            pub fn parent_op(x: u64) -> u64 ! Async {
                let r: u64 = svc::net::svc::child_op(x).await
                r
            }
        "#;

        db.set_files([
            ("caller.tr".into(), caller_src.into()),
            ("svc.spec.tr".into(), spec_src.into()),
            ("svc.tr".into(), callee_v1.into()),
        ])
        .unwrap();

        // Initial proof & layout queries for parent_op
        let p1 = db.query_proof("parent_op", caller_src, &["net.svc".into()], || {
            ProofStatus::proven("sha256:initial", ProofTier::Tier0Builtin, "sha256:k1")
        });
        assert!(p1.is_proven());
        let l1 = db.query_async_frame_layout("parent_op").unwrap();
        assert_eq!(db.metrics.proof_cache_misses, 1);
        assert_eq!(db.metrics.layout_rebuilds, 1);

        // Edit callee body ONLY: keep an extra `u64` local live across `.await`!
        let callee_v2 = r#"
            impl net.svc {
                pub fn child_op(x: u64) -> u64 ! Async {
                    let extra_live: u64 = x + 1
                    let y: u64 = ping(x).await
                    y + extra_live
                }
            }
        "#;
        db.set_file("svc.tr", callee_v2).unwrap();

        // Caller proof MUST be a cache HIT (0 re-verifications!)
        let p2 = db.query_proof("parent_op", caller_src, &["net.svc".into()], || {
            panic!("caller proof must remain cached when only callee body changes!")
        });
        assert_eq!(p1, p2);
        assert_eq!(db.metrics.proof_cache_hits, 1);
        assert_eq!(db.metrics.proof_cache_misses, 1);

        // Caller FutureFrame layout MUST rebuild and reflect the extra 8 bytes!
        let l2 = db.query_async_frame_layout("parent_op").unwrap();
        assert!(
            l2.total_size > l1.total_size,
            "caller FutureFrame must grow when callee keeps extra local across await ({} -> {})",
            l1.total_size,
            l2.total_size
        );
        assert_eq!(db.metrics.layout_rebuilds, 2);
    }

    /// Verifies Issue #19 (Spec v0.3):
    /// Effect-polymorphic `[!E]` combinators instantiated with `! Async` callbacks maintain
    /// Proof-vs-Layout graph separation: editing either the async callback body OR the
    /// combinator body rebuilds `FutureFrame` layouts without invalidating cached proofs,
    /// while pure/sync callers incur zero `FutureFrame` layout entries.
    #[test]
    fn poly_async_combinator_edit_rebuilds_layout_without_invalidating_proof() {
        let mut db = TroutDb::new();
        let spec_src = r#"
            pub(package) spec net.svc {
                pub fn child_op(x: u64) -> u64 ! Async
                  ens ret >= x
            }
        "#;
        let callee_v1 = r#"
            impl net.svc {
                pub fn child_op(x: u64) -> u64 ! Async {
                    let y: u64 = ping(x).await
                    y
                }
            }
        "#;
        let comb_v1 = r#"
            pub fn retry_twice[!E](x: u64, f: fn(u64) -> u64 ! E) -> u64 ! E {
                let a: u64 = f(x)
                let b: u64 = f(a)
                a + b
            }
        "#;
        let caller_src = r#"use svc
            use comb::retry_twice
            pub fn async_caller(x: u64) -> u64 ! Async {
                let r: u64 = retry_twice[!Async](x, |v| svc::net::svc::child_op(v).await)
                r
            }
            pub fn sync_caller(x: u64) -> u64 {
                retry_twice(x, |v| v + 1)
            }
        "#;

        db.set_files([
            ("caller.tr".into(), caller_src.into()),
            ("svc.spec.tr".into(), spec_src.into()),
            ("svc.tr".into(), callee_v1.into()),
            ("comb.tr".into(), comb_v1.into()),
        ])
        .unwrap();
        let comb_instance = format!(
            "{}[!Async]",
            trout_check::pkg::qualified_pkg_symbol("<loose>::comb", "retry_twice")
        );

        let checked = db.check(CheckOptions {
            strict_verify: false,
        });
        assert!(
            checked.diagnostics.is_empty(),
            "unexpected diagnostics: {:?}",
            checked.diagnostics
        );
        // Pure/sync caller must NOT have an Async FutureFrame layout entry!
        assert!(db.query_async_frame_layout("sync_caller").is_none());

        let p1 = db.query_proof("async_caller", caller_src, &["net.svc".into()], || {
            ProofStatus::proven("sha256:poly_initial", ProofTier::Tier0Builtin, "sha256:pk1")
        });
        assert!(p1.is_proven());
        let comb_l1 = db.query_async_frame_layout(&comb_instance).unwrap();
        let caller_l1 = db.query_async_frame_layout("async_caller").unwrap();
        assert!(caller_l1.total_size >= comb_l1.total_size);

        // Edit 1: Add an extra u64 live across `.await` inside async callback callee `child_op`!
        let callee_v2 = r#"
            impl net.svc {
                pub fn child_op(x: u64) -> u64 ! Async {
                    let extra_cb: u64 = x + 3
                    let y: u64 = ping(x).await
                    y + extra_cb
                }
            }
        "#;
        db.set_file("svc.tr", callee_v2).unwrap();

        let p2 = db.query_proof("async_caller", caller_src, &["net.svc".into()], || {
            panic!(
                "async_caller proof must stay cached when only async callback callee body changes!"
            );
        });
        assert_eq!(p1, p2);
        assert_eq!(db.metrics.proof_cache_hits, 1);

        let caller_l2 = db.query_async_frame_layout("async_caller").unwrap();
        assert!(
            caller_l2.total_size > caller_l1.total_size,
            "async_caller FutureFrame must grow when async callback callee grows ({} -> {})",
            caller_l1.total_size,
            caller_l2.total_size
        );

        // Edit 2: Add an extra u64 live across `f(...)` inside the polymorphic combinator `retry_twice`!
        let comb_v2 = r#"
            pub fn retry_twice[!E](x: u64, f: fn(u64) -> u64 ! E) -> u64 ! E {
                let extra_comb: u64 = x + 7
                let a: u64 = f(x)
                let b: u64 = f(a)
                a + b + extra_comb
            }
        "#;
        db.set_file("comb.tr", comb_v2).unwrap();

        let p3 = db.query_proof("async_caller", caller_src, &["net.svc".into()], || {
            panic!("async_caller proof must stay cached when only combinator body changes!");
        });
        assert_eq!(p1, p3);
        assert_eq!(db.metrics.proof_cache_hits, 2);

        let comb_l2 = db.query_async_frame_layout(&comb_instance).unwrap();
        let caller_l3 = db.query_async_frame_layout("async_caller").unwrap();
        assert!(
            comb_l2.total_size > comb_l1.total_size,
            "combinator FutureFrame must grow when combinator keeps extra local across callback ({} -> {})",
            comb_l1.total_size,
            comb_l2.total_size
        );
        assert!(
            caller_l3.total_size > caller_l2.total_size,
            "async_caller FutureFrame must grow when polymorphic combinator frame grows ({} -> {})",
            caller_l2.total_size,
            caller_l3.total_size
        );
    }

    #[test]
    fn persistent_disk_cache_reuses_proofs_and_objects_and_rejects_tampered_entries() {
        let cache_dir =
            std::env::temp_dir().join(format!("trout_db_disk_cache_{}", std::process::id()));
        let _ = fs::remove_dir_all(&cache_dir);

        let src = r#"
            pub fn clamp(x: i64, lo: i64, hi: i64) -> i64
              req lo <= hi
              ens ret >= lo && ret <= hi
            {
                if x < lo { lo } else if x > hi { hi } else { x }
            }
        "#;

        // Cold session: writes proof and object to disk
        let proof_v1 = {
            let mut db1 = object_cache_db(&cache_dir);
            db1.set_file("clamp.tr", src).unwrap();
            let p = db1.query_proof("clamp", src, &[], || {
                ProofStatus::proven("sha256:abc123", ProofTier::Tier0Builtin, "sha256:ck1")
            });
            assert_eq!(db1.metrics.proof_cache_misses, 1);
            assert_eq!(db1.metrics.disk_proof_writes, 1);

            let (obj, hit) = db1
                .query_object::<String, _>("llvm", "thin", "mir_fp_1", || {
                    Ok(b"BC\xc0\xdeFAKE_THINLTO_OBJECT".to_vec())
                })
                .unwrap();
            assert!(!hit);
            assert_eq!(obj, b"BC\xc0\xdeFAKE_THINLTO_OBJECT");
            assert_eq!(db1.metrics.disk_object_misses, 1);
            p
        };

        // Warm session (brand new TroutDb instance): MUST hit disk cache with ZERO recomputation!
        {
            let mut db2 = object_cache_db(&cache_dir);
            db2.set_file("clamp.tr", src).unwrap();
            let p2 = db2.query_proof("clamp", src, &[], || {
                panic!("warm disk proof cache MUST hit without recomputing!");
            });
            assert_eq!(p2, proof_v1);
            assert_eq!(db2.metrics.disk_proof_hits, 1);
            assert_eq!(db2.metrics.proof_cache_misses, 0);

            let (obj2, hit2) = db2
                .query_object::<String, _>("llvm", "thin", "mir_fp_1", || {
                    panic!("warm disk object cache MUST hit without recompiling!");
                })
                .unwrap();
            assert!(hit2);
            assert_eq!(obj2, b"BC\xc0\xdeFAKE_THINLTO_OBJECT");
            assert_eq!(db2.metrics.disk_object_hits, 1);
        }

        // Tamper with cached proof & object files -> integrity MAC MUST reject & recompute!
        for entry in fs::read_dir(cache_dir.join("proofs")).unwrap() {
            let p = entry.unwrap().path();
            if p.extension().and_then(|e| e.to_str()) == Some("proof") {
                let s = fs::read_to_string(&p).unwrap().replace("abc123", "FORGED");
                fs::write(&p, s).unwrap();
            }
        }
        for entry in fs::read_dir(cache_dir.join("objects")).unwrap() {
            let p = entry.unwrap().path();
            if p.extension().and_then(|e| e.to_str()) == Some("o") {
                fs::write(&p, b"CORRUPTED_BYTES").unwrap();
            }
        }

        {
            let mut db3 = object_cache_db(&cache_dir);
            db3.set_file("clamp.tr", src).unwrap();
            let mut recomputed_proof = false;
            let p3 = db3.query_proof("clamp", src, &[], || {
                recomputed_proof = true;
                ProofStatus::proven("sha256:fresh", ProofTier::Tier0Builtin, "sha256:ck2")
            });
            assert!(recomputed_proof, "tampered proof cache MUST be rejected!");
            assert_eq!(db3.metrics.disk_proof_hits, 0);
            assert!(p3.is_proven());

            let (obj3, hit3) = db3
                .query_object::<String, _>("llvm", "thin", "mir_fp_1", || {
                    Ok(b"REBUILT_VALID_OBJ".to_vec())
                })
                .unwrap();
            assert!(!hit3, "tampered object cache MUST be rejected!");
            assert_eq!(obj3, b"REBUILT_VALID_OBJ");
        }

        let _ = fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn object_cache_rejects_public_digest_forgery_and_preserves_warm_hits() {
        let cache_dir =
            std::env::temp_dir().join(format!("trout_db_object_auth_{}", std::process::id()));
        let _ = fs::remove_dir_all(&cache_dir);

        let mut cold = object_cache_db(&cache_dir);
        let cache_key = cold.object_cache_key("llvm", "thin", "authenticated-mir");
        let (original, hit) = cold
            .query_object::<String, _>("llvm", "thin", "authenticated-mir", || {
                Ok(b"TRUSTED_COMPILER_OBJECT".to_vec())
            })
            .unwrap();
        assert!(!hit);
        assert_eq!(original, b"TRUSTED_COMPILER_OBJECT");

        let forged = b"FORGED_NATIVE_OBJECT";
        let mut public_digest = Sha256::new();
        public_digest.update(b"trout-object-entry-mac-v1\0");
        public_digest.update(KERNEL_VERSION.as_bytes());
        public_digest.update(b"\0");
        public_digest.update(cache_key.as_bytes());
        public_digest.update(b"\0");
        public_digest.update(forged);
        let forged_mac = format!("sha256:{}", public_digest.finalize_hex());
        let object_dir = cache_dir.join("objects");
        fs::write(
            object_dir.join(format!("{}.o", forged_mac.strip_prefix("sha256:").unwrap())),
            forged,
        )
        .unwrap();
        fs::write(
            object_dir.join(format!(
                "{}.mac",
                cache_key.strip_prefix("sha256:").unwrap()
            )),
            forged_mac,
        )
        .unwrap();

        let mut rebuilt = false;
        let (trusted, forged_hit) = object_cache_db(&cache_dir)
            .query_object::<String, _>("llvm", "thin", "authenticated-mir", || {
                rebuilt = true;
                Ok(b"TRUSTED_RECOMPILED_OBJECT".to_vec())
            })
            .unwrap();
        assert!(rebuilt, "a publicly forgeable digest must be a cache miss");
        assert!(!forged_hit);
        assert_eq!(trusted, b"TRUSTED_RECOMPILED_OBJECT");

        let (warm, warm_hit) = object_cache_db(&cache_dir)
            .query_object::<String, _>("llvm", "thin", "authenticated-mir", || {
                panic!("an authenticated warm entry must not recompile")
            })
            .unwrap();
        assert!(warm_hit);
        assert_eq!(warm, b"TRUSTED_RECOMPILED_OBJECT");
        let _ = fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn object_cache_auth_key_is_private_external_and_stable() {
        let base = std::env::temp_dir().join(format!("trout_db_object_key_{}", std::process::id()));
        let cache_dir = base.join("cache");
        let auth_dir = base.join("auth");
        let _ = fs::remove_dir_all(&base);

        let first = load_or_create_object_cache_auth_key_in(&cache_dir, &auth_dir).unwrap();
        let second = load_or_create_object_cache_auth_key_in(&cache_dir, &auth_dir).unwrap();
        assert_eq!(first, second);
        assert!(!auth_dir.starts_with(&cache_dir));
        let key_path = fs::read_dir(&auth_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .next()
            .unwrap();
        assert_eq!(fs::metadata(&key_path).unwrap().len(), 32);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                fs::metadata(&auth_dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(key_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let overlap_cache = base.join("overlap");
        let overlap_auth = overlap_cache.join("keys");
        assert_eq!(
            load_or_create_object_cache_auth_key_in(&overlap_cache, &overlap_auth)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        let _ = fs::remove_dir_all(&base);
    }

    /// A cached symbol keeps its obligations: a fresh session gets back the verdict and the
    /// exact obligations text, and an entry whose obligations were edited is a miss.
    #[test]
    fn cached_symbol_keeps_its_obligations_and_rejects_edited_ones() {
        let cache_dir =
            std::env::temp_dir().join(format!("trout_db_sym_cache_{}", std::process::id()));
        let _ = fs::remove_dir_all(&cache_dir);
        let status = ProofStatus::proven("sha256:abc", ProofTier::Tier0Builtin, "sha256:ck");
        let obligations = "V0104\tpostcondition_proven\t1..2\t-\ttier0_builtin\tsha256:c\tsha256:k\ttier0\tmsg=1\nV0108\toverflow_proven\t3..4\t-\ttier0_builtin\tsha256:c\tsha256:k\ttier0\tm";
        TroutDb::new()
            .with_disk_cache(&cache_dir)
            .store_cached_verified_symbol("f", "sha256:spec", "ws", &status, obligations);

        let mut warm = TroutDb::new().with_disk_cache(&cache_dir);
        assert_eq!(
            warm.load_cached_verified_symbol("f", "sha256:spec", "ws"),
            Some((status.clone(), obligations.to_string()))
        );
        assert_eq!(warm.metrics.disk_proof_hits, 1);

        for entry in fs::read_dir(cache_dir.join("proofs")).unwrap() {
            let p = entry.unwrap().path();
            let text = fs::read_to_string(&p).unwrap();
            assert!(text.contains("obligations="), "{text}");
            let edited: String = text
                .lines()
                .map(|l| match l.strip_prefix("obligations=") {
                    Some(hex) => format!("obligations={}\n", hex.replace('1', "0")),
                    None => format!("{l}\n"),
                })
                .collect();
            fs::write(&p, edited).unwrap();
        }
        let mut tampered = TroutDb::new().with_disk_cache(&cache_dir);
        assert_eq!(
            tampered.load_cached_verified_symbol("f", "sha256:spec", "ws"),
            None
        );
        let _ = fs::remove_dir_all(&cache_dir);
    }

    /// Writes the single `.proof` file of a fresh cache dir as an entry with the given
    /// fields, MAC'd under `tag`.
    fn write_proof_entry(cache_dir: &Path, tag: &[u8], tier: &str, cert: &str, ck: &str) {
        let proofs = cache_dir.join("proofs");
        let entry = fs::read_dir(&proofs)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().and_then(|e| e.to_str()) == Some("proof"))
            .unwrap();
        let text = fs::read_to_string(&entry).unwrap();
        let field = |name: &str| {
            text.lines()
                .find_map(|l| l.strip_prefix(&format!("{name}=")))
                .unwrap()
                .to_string()
        };
        let obligations = field("obligations");
        let hex = entry.file_stem().unwrap().to_str().unwrap();
        let key = format!("sha256:{hex}");
        let mac = TroutDb::proof_entry_mac_tagged(tag, &key, tier, cert, ck, &obligations);
        let body = format!(
            "kernel_version={KERNEL_VERSION}\ntier={tier}\ncert_hash={cert}\ncache_key={ck}\nobligations={obligations}\nentry_mac={mac}\n"
        );
        fs::write(&entry, body).unwrap();
    }

    const CLAMP_SRC: &str = "pub fn clamp(x: i64) -> i64 { x }";
    const V3_TAG: &[u8] = b"trout-proof-entry-mac-v3\0";

    fn seed_disk_proof(cache_dir: &Path, status: ProofStatus) {
        let _ = fs::remove_dir_all(cache_dir);
        let mut db = TroutDb::new().with_disk_cache(cache_dir);
        db.set_file("clamp.tr", CLAMP_SRC).unwrap();
        db.query_proof("clamp", CLAMP_SRC, &[], || status);
        assert_eq!(db.metrics.disk_proof_writes, 1);
    }

    fn disk_proof_is_hit(cache_dir: &Path) -> Option<ProofStatus> {
        let mut db = TroutDb::new().with_disk_cache(cache_dir);
        db.set_file("clamp.tr", CLAMP_SRC).unwrap();
        let mut recomputed = false;
        let got = db.query_proof("clamp", CLAMP_SRC, &[], || {
            recomputed = true;
            ProofStatus::Unknown {
                reason: trout_kernel::UnknownReason::RlimitExceeded,
                detail: String::new(),
            }
        });
        if recomputed {
            assert_eq!(db.metrics.disk_proof_hits, 0);
            None
        } else {
            assert_eq!(db.metrics.disk_proof_hits, 1);
            Some(got)
        }
    }

    #[test]
    fn disk_proof_round_trips_without_certificate() {
        let cache_dir =
            std::env::temp_dir().join(format!("trout_db_nocert_{}", std::process::id()));
        seed_disk_proof(&cache_dir, ProofStatus::proven_without_certificate());
        assert_eq!(
            disk_proof_is_hit(&cache_dir),
            Some(ProofStatus::proven_without_certificate())
        );
        let _ = fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn disk_proof_rejects_v2_entry() {
        let cache_dir = std::env::temp_dir().join(format!("trout_db_v2_{}", std::process::id()));
        seed_disk_proof(
            &cache_dir,
            ProofStatus::proven("sha256:c", ProofTier::Tier0Builtin, "sha256:k"),
        );
        write_proof_entry(
            &cache_dir,
            b"trout-proof-entry-mac-v2\0",
            "tier0_builtin",
            "sha256:c",
            "sha256:k",
        );
        assert_eq!(disk_proof_is_hit(&cache_dir), None);
        // The same fields under the v3 tag load, so the miss above is the tag alone.
        write_proof_entry(&cache_dir, V3_TAG, "tier0_builtin", "sha256:c", "sha256:k");
        assert!(disk_proof_is_hit(&cache_dir).is_some());
        let _ = fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn disk_proof_rejects_cross_shaped_entry() {
        let cache_dir = std::env::temp_dir().join(format!("trout_db_cross_{}", std::process::id()));
        // A cert-less entry relabelled as a Tier 0 entry with placeholder fields.
        seed_disk_proof(&cache_dir, ProofStatus::proven_without_certificate());
        write_proof_entry(&cache_dir, V3_TAG, "tier0_builtin", "-", "-");
        assert_eq!(disk_proof_is_hit(&cache_dir), None);
        // A certificate-bearing entry relabelled as cert-less.
        seed_disk_proof(
            &cache_dir,
            ProofStatus::proven("sha256:c", ProofTier::Tier0Builtin, "sha256:k"),
        );
        write_proof_entry(&cache_dir, V3_TAG, "none", "sha256:c", "sha256:k");
        assert_eq!(disk_proof_is_hit(&cache_dir), None);
        let _ = fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn task_group_budget_query_tracks_target_and_child_pool_invalidation() {
        let mut db = TroutDb::new();
        let spec_src = r#"
            pub(package) spec work.svc {
                pub fn handle(x: i64) -> i64 ! Async
                  ens ret >= x
            }
        "#;
        let impl_v1 = r#"
            impl work.svc {
                pub fn handle(x: i64) -> i64 ! Async {
                    pool scratch = StackPool::fixed(512)
                    let y: i64 = ping(x).await
                    y
                }
            }
        "#;
        let worker_src = r#"use svc
            pub fn parent_worker(x: i64) -> i64 ! Async {
                let r: i64 = svc::work::svc::handle(x).await
                r
            }
        "#;
        db.set_files([
            ("worker.tr".into(), worker_src.into()),
            ("svc.spec.tr".into(), spec_src.into()),
            ("svc.tr".into(), impl_v1.into()),
        ])
        .unwrap();

        db.set_target(TargetProfile::LINUX_X64);
        let b64 = db.query_task_group_budget("parent_worker", 16).unwrap();
        assert_eq!(b64.pointer_bytes, 8);
        assert!(b64.child_pool_bytes_per_slot >= 512);

        db.set_target(TargetProfile::WASM32_WASIP1);
        let b32 = db.query_task_group_budget("parent_worker", 16).unwrap();
        assert_eq!(b32.pointer_bytes, 4);
        assert!(b32.total_runtime_bytes < b64.total_runtime_bytes);

        // Proof stays cached while editing the callee's internal child StackPool invalidates layout.
        db.set_target(TargetProfile::LINUX_X64);
        let p1 = db.query_proof("parent_worker", worker_src, &["work.svc".into()], || {
            ProofStatus::proven("sha256:p1", ProofTier::Tier0Builtin, "sha256:k1")
        });
        let impl_v2 = r#"
            impl work.svc {
                pub fn handle(x: i64) -> i64 ! Async {
                    pool scratch = StackPool::fixed(2048)
                    let y: i64 = ping(x).await
                    y
                }
            }
        "#;
        db.set_file("svc.tr", impl_v2).unwrap();
        let p2 = db.query_proof("parent_worker", worker_src, &["work.svc".into()], || {
            panic!("caller proof must remain valid when only callee child StackPool size changes");
        });
        assert_eq!(p1, p2);
        let b64_v2 = db.query_task_group_budget("parent_worker", 16).unwrap();
        assert!(b64_v2.child_pool_bytes_per_slot > b64.child_pool_bytes_per_slot);
        assert!(b64_v2.total_frames_pool_bytes > b64.total_frames_pool_bytes);
        assert_eq!(db.query_task_group_budget("parent_worker", 0), None);
    }
}
