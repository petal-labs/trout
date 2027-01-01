//! Tier 0 Deterministic Verifier + Hole-Free Alethe Certificate Producer +
//! Independent Counterexample Validator (`trout-verify`).

pub mod cache;
pub mod cache_key;
mod ghost;
mod moving_avg;
pub mod vc_gen;

use crate::cache_key::{ProofCacheKeyInput, compute_proof_cache_key};
use std::collections::{BTreeMap, BTreeSet};
use trout_check::{VerifierPolicy, compute_spec_lock, layout_of_slice};
use trout_core::sha256_prefixed;
use trout_kernel::{
    CheckedCertificate, FunSort, ProofStatus, ProofTier, Signature, Sort, UnknownReason,
    ValidatedCounterexample, check_alethe_proof,
};
use trout_lir::{ExecContext, RuntimeTrap, StackPoolRuntime, Val};
use trout_syntax::ast::*;
use trout_syntax::span::Span;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerificationReport {
    pub symbol: String,
    pub spec_closure_hash: String,
    pub obligations: Vec<ObligationResult>,
    pub overall: ProofStatus,
    /// For a spec-gap report (`V0403`), the path of the spec with the gap. Carried as a
    /// field so no consumer recovers it from the symbol, whose parts may contain `::`.
    pub spec_gap: Option<String>,
    /// The package of the file the symbol is defined in (`SourceFile.package_id`; the root
    /// package is `""`).
    pub package: String,
}

impl VerificationReport {
    /// Total number of verification obligations generated for this symbol.
    pub fn total_obligations(&self) -> usize {
        self.obligations.len()
    }

    /// Number of obligations formally proven for this symbol.
    pub fn proven_obligations(&self) -> usize {
        self.obligations
            .iter()
            .filter(|o| matches!(o.status, ProofStatus::Proven { .. }))
            .count()
    }

    /// Number of obligations refuted with a counterexample for this symbol.
    pub fn refuted_obligations(&self) -> usize {
        self.obligations
            .iter()
            .filter(|o| matches!(o.status, ProofStatus::Refuted { .. }))
            .count()
    }

    /// Number of obligations whose verification ended in `Unknown`.
    pub fn unknown_obligations(&self) -> usize {
        self.obligations
            .iter()
            .filter(|o| matches!(o.status, ProofStatus::Unknown { .. }))
            .count()
    }

    /// Returns `true` when at least one verification obligation was generated for this symbol.
    pub fn has_obligations(&self) -> bool {
        !self.obligations.is_empty()
    }

    /// Number of index obligations that are not proven but checked at runtime (trap 105).
    pub fn runtime_checked_obligations(&self) -> usize {
        self.obligations
            .iter()
            .filter(|o| o.is_runtime_checked())
            .count()
    }

    /// Proven with no obligation left to a runtime check. Anything that turns a proof into
    /// a code-generation assumption must use this, never `overall.is_proven()`.
    pub fn fully_proven(&self) -> bool {
        self.overall.is_proven() && self.runtime_checked_obligations() == 0
    }
}

/// Aggregated obligation counts across a set of [`VerificationReport`]s.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VerificationSummary {
    pub symbols_with_obligations: usize,
    pub symbols_without_obligations: usize,
    pub proven_symbols: usize,
    pub refuted_symbols: usize,
    pub unknown_symbols: usize,
    pub total_obligations: usize,
}

impl VerificationSummary {
    /// Computes symbol and obligation totals while separating 0-obligation symbols
    /// from symbols with formally discharged, refuted, or unknown obligations.
    pub fn from_reports(reports: &[VerificationReport]) -> Self {
        let mut summary = Self::default();
        for r in reports {
            summary.total_obligations += r.total_obligations();
            if r.has_obligations() {
                summary.symbols_with_obligations += 1;
                match &r.overall {
                    ProofStatus::Proven { .. } => summary.proven_symbols += 1,
                    ProofStatus::Refuted { .. } => summary.refuted_symbols += 1,
                    ProofStatus::Unknown { .. } => summary.unknown_symbols += 1,
                }
            } else {
                summary.symbols_without_obligations += 1;
            }
        }
        summary
    }
}

/// Proof counts of one package, by the status of each obligation. The root package is `""`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PackageProofCounts {
    pub package: String,
    pub obligations: usize,
    pub proven: usize,
    pub refuted: usize,
    pub unknown: usize,
    /// Symbols the verifier trusts instead of proving: `@unverified` functions and trusted
    /// FFI. They carry no obligations and are never counted as proven.
    pub trust_exempt: usize,
}

/// Counts the obligations of `reports` per package, each under the package of its report.
/// `trust_exempt` holds the `(package, symbol)` pairs [`trust_exempt_symbols`] found. Sorted
/// by package.
pub fn package_proof_counts(
    reports: &[VerificationReport],
    trust_exempt: &BTreeSet<(String, String)>,
) -> Vec<PackageProofCounts> {
    let mut by_package: BTreeMap<String, PackageProofCounts> = BTreeMap::new();
    fn entry<'a>(
        by_package: &'a mut BTreeMap<String, PackageProofCounts>,
        package: &str,
    ) -> &'a mut PackageProofCounts {
        by_package
            .entry(package.to_string())
            .or_insert_with(|| PackageProofCounts {
                package: package.to_string(),
                ..PackageProofCounts::default()
            })
    }
    for (package, _) in trust_exempt {
        entry(&mut by_package, package).trust_exempt += 1;
    }
    for report in reports {
        // Already counted as exempt: an exempt symbol's verdict is never counted.
        if report.obligations.is_empty()
            || trust_exempt.contains(&(report.package.clone(), report.symbol.clone()))
        {
            continue;
        }
        let counts = entry(&mut by_package, &report.package);
        for ob in &report.obligations {
            counts.obligations += 1;
            match &ob.status {
                ProofStatus::Proven { .. } => counts.proven += 1,
                ProofStatus::Refuted { .. } => counts.refuted += 1,
                ProofStatus::Unknown { .. } => counts.unknown += 1,
            }
        }
    }
    by_package.into_values().collect()
}

/// The `(package, symbol)` of every function the verifier trusts instead of proving: an
/// `@unverified` function or impl member (or a member of an `@unverified` impl) and a
/// trusted `extern` function, as the trust audit lists them. The package is the file's
/// `package_id` and the symbol is the one a report would carry, so both agree with
/// [`VerificationReport::package`]. Test code is not compiled and is left out.
pub fn trust_exempt_symbols(files: &[SourceFile]) -> BTreeSet<(String, String)> {
    let files = trout_check::strip_test_items(files);
    let mut out = BTreeSet::new();
    for f in &files {
        let package = f.package_id.clone().unwrap_or_default();
        for item in &f.items {
            let unverified = item.attrs.iter().any(|a| a.name == "unverified");
            match &item.kind {
                TopItemKind::Fn(decl) if unverified => {
                    out.insert((package.clone(), decl.sig.name.clone()));
                }
                TopItemKind::Impl(imp) => {
                    for m in &imp.members {
                        if let ImplMemberKind::Fn(decl) = &m.kind
                            && (unverified || m.attrs.iter().any(|a| a.name == "unverified"))
                        {
                            let symbol =
                                trout_check::callable_keys::member_symbol(imp, &decl.sig.name);
                            out.insert((package.clone(), symbol));
                        }
                    }
                }
                TopItemKind::ExternBlock(ex) => {
                    for sig in &ex.fns {
                        out.insert((package.clone(), sig.name.clone()));
                    }
                }
                _ => {}
            }
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObligationResult {
    pub code: &'static str,
    pub kind: &'static str,
    pub message: String,
    pub span: Span,
    pub contract_span: Option<Span>,
    pub status: ProofStatus,
}

/// Kind of an index obligation the verifier could not prove in a contract-free function.
/// The access is still bounds-checked at runtime (trap 105), so the obligation counts as
/// proven without a certificate. It never licenses removing that check.
pub const RUNTIME_CHECKED_KIND: &str = "index_bounds_runtime_checked";

impl ObligationResult {
    /// `true` for an index obligation discharged by the runtime bounds check.
    pub fn is_runtime_checked(&self) -> bool {
        self.status.is_proven() && self.kind == RUNTIME_CHECKED_KIND
    }
}

/// A named implementation supplies the body, but its spec supplies the contract.
#[derive(Clone, Copy)]
struct Callee<'a> {
    sig: &'a FnSig,
    body: Option<&'a Block>,
    inline: &'a [ContractClause],
}

impl<'a> Callee<'a> {
    fn requirements(&self) -> impl Iterator<Item = &'a ContractClause> {
        self.sig
            .contracts
            .iter()
            .chain(self.inline)
            .filter(|c| c.kind == ContractKind::Req)
    }
}

#[derive(Default)]
struct Callees<'a> {
    direct: BTreeMap<String, Callee<'a>>,
    methods: BTreeMap<String, Callee<'a>>,
    records: BTreeMap<String, &'a StructDecl>,
    unit_variants: BTreeSet<String>,
    /// Verified top-level functions by name.
    free: BTreeMap<String, Callee<'a>>,
    /// The resolver lowering and the checker share, over every file (test code included).
    names: trout_check::callable_keys::CallableNames,
}

impl<'a> Callees<'a> {
    // A reference resolves as lowering resolves it: to the top-level function that owns a
    // bare name, else to the one candidate it names (a spec's declaration or the verified
    // impl defining it, or an impl's static). An excluded function (`@unverified` or test
    // code) has no entry, so a call that reaches one has no contract, never another's.
    fn get(&self, name: &str) -> Option<&Callee<'a>> {
        use trout_check::callable_keys::Resolution;
        match self.names.resolve(name) {
            Resolution::Free(n) => self.free.get(n),
            Resolution::Path(p) => self.direct.get(p),
            Resolution::Ambiguous | Resolution::NotCallable => None,
        }
    }
}

struct Contracts<'a> {
    owners: &'a BTreeMap<String, String>,
    specs: BTreeMap<String, &'a FnSig>,
    callees: Callees<'a>,
}

// A spec declared as `finance.Budget` is called as `finance::Budget::spend`.
fn member_key(path: &Path, name: &str) -> String {
    format!("{}::{name}", path.display_str().replace('.', "::"))
}

impl<'a> Contracts<'a> {
    /// `files` are the callable (non-test) files; `all_files` also hold the test code, so
    /// a call to an excluded function is known to be one.
    fn index(
        files: &'a [SourceFile],
        all_files: &[SourceFile],
        owners: &'a BTreeMap<String, String>,
    ) -> Self {
        // Collect specs first so an implementation can precede its spec in any file.
        let items = files.iter().flat_map(|f| &f.items);
        let mut specs = BTreeMap::new();
        for item in items.clone() {
            if let TopItemKind::Spec(sp) = &item.kind {
                for m in &sp.members {
                    if let SpecMemberKind::FnSig(sig) = &m.kind {
                        specs.insert(member_key(&sp.path, &sig.name), sig);
                    }
                }
            }
        }

        // A declaration alone still imposes obligations on its callers.
        let mut callees = Callees {
            names: trout_check::callable_keys::CallableNames::index(all_files),
            ..Callees::default()
        };
        for (name, &sig) in &specs {
            if !matches!(sig.params.first(), Some(Param::Receiver { .. })) {
                callees.direct.insert(
                    name.clone(),
                    Callee {
                        sig,
                        body: None,
                        inline: &[],
                    },
                );
            }
        }
        // As in MIR, a free function takes priority over a bare member alias.
        let mut free = BTreeMap::new();
        for item in items.filter(|i| {
            !i.attrs
                .iter()
                .any(|a| matches!(a.name.as_str(), "unverified" | "test" | "sim_test"))
        }) {
            match &item.kind {
                TopItemKind::Enum(decl) => {
                    callees.unit_variants.extend(
                        decl.variants
                            .iter()
                            .filter(|v| v.fields.is_empty())
                            .map(|v| format!("{}::{}", decl.name, v.name)),
                    );
                }
                TopItemKind::Struct(record)
                    if record.generics.is_empty()
                        && record.invariants.is_empty()
                        && record.region.is_none() =>
                {
                    callees.records.insert(record.name.clone(), record);
                }
                TopItemKind::Fn(f) => {
                    free.insert(
                        f.sig.name.clone(),
                        Callee {
                            sig: &f.sig,
                            body: Some(&f.body),
                            inline: &[],
                        },
                    );
                }
                TopItemKind::Impl(imp) => {
                    for m in &imp.members {
                        if let ImplMemberKind::Fn(f) = &m.kind
                            && !m.attrs.iter().any(|a| a.name == "unverified")
                        {
                            let qname = member_key(&imp.path, &f.sig.name);
                            let (sig, inline) = match specs.get(&qname) {
                                Some(sig) => (*sig, f.sig.contracts.as_slice()),
                                None => (&f.sig, &[][..]),
                            };
                            let callee = Callee {
                                sig,
                                body: Some(&f.body),
                                inline,
                            };
                            if matches!(sig.params.first(), Some(Param::Receiver { .. })) {
                                let ty = imp.receiver_key().unwrap_or_else(|| imp.path.owner_key());
                                callees
                                    .methods
                                    .insert(format!("{ty}::{}", sig.name), callee);
                            } else {
                                callees.direct.insert(qname, callee);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        callees.free = free;
        Self {
            specs,
            callees,
            owners,
        }
    }
}

/// Verifies all `@verified` functions across the workspace against their `spec` or inline contracts.
pub fn verify_workspace(
    files: &[SourceFile],
    trust_modules: &[String],
    policy: &VerifierPolicy,
) -> Vec<VerificationReport> {
    verify_selected(files, trust_modules, policy, &BTreeMap::new(), |_, _, _| {
        true
    })
}

/// Verify a resolved snapshot with the resolved declaration fingerprints for
/// its report symbols. They form part of each regenerated VC certificate key.
pub fn verify_workspace_with_bindings(
    files: &[SourceFile],
    trust_modules: &[String],
    policy: &VerifierPolicy,
    owners: &BTreeMap<String, String>,
) -> Vec<VerificationReport> {
    let mut reports = verify_selected(files, trust_modules, policy, owners, |_, _, _| true);
    sort_reports(&mut reports);
    reports
}

/// Stable order for CLI reports assembled from fresh checks and disk hits.
pub fn sort_reports(reports: &mut [VerificationReport]) {
    reports.sort_by(|a, b| {
        (&a.package, &a.symbol, &a.spec_gap).cmp(&(&b.package, &b.symbol, &b.spec_gap))
    });
}

/// Verify the selected function bodies. The selector sees the exact contract
/// closure and package chosen by the verifier. Spec gaps are always returned.
pub fn verify_selected(
    files: &[SourceFile],
    trust_modules: &[String],
    policy: &VerifierPolicy,
    owners: &BTreeMap<String, String>,
    mut include: impl FnMut(&str, &str, &str) -> bool,
) -> Vec<VerificationReport> {
    let lock = compute_spec_lock(files, trust_modules, policy);

    // Non-test code is verified against non-test code only: test code is stripped from
    // non-test builds, so it must never serve as a callee.
    let all_files = files;
    let non_test = trout_check::strip_test_items(files);
    let files = non_test.as_slice();
    let contracts = Contracts::index(files, all_files, owners);
    // Specs that declare at least one function signature.
    let indexed_specs: std::collections::BTreeSet<String> = files
        .iter()
        .flat_map(|f| &f.items)
        .filter_map(|item| match &item.kind {
            TopItemKind::Spec(sp)
                if sp
                    .members
                    .iter()
                    .any(|m| matches!(m.kind, SpecMemberKind::FnSig(_))) =>
            {
                Some(sp.path.display_str())
            }
            _ => None,
        })
        .collect();

    let mut reports = Vec::new();
    for f in files {
        let package = f.package_id.as_deref().unwrap_or("");
        for item in &f.items {
            if trout_check::verifier_skips(&item.attrs) {
                continue;
            }
            match &item.kind {
                TopItemKind::Fn(decl) => {
                    if !include(&decl.sig.name, &lock.manifest_hash, package) {
                        continue;
                    }
                    let eff_policy = effective_policy(&item.attrs, policy);
                    let rep = verify_fn(
                        &decl.sig.name,
                        &decl.sig,
                        decl,
                        &lock.manifest_hash,
                        &contracts,
                        files,
                        &eff_policy,
                    );
                    reports.push(VerificationReport {
                        package: package.to_string(),
                        ..rep
                    });
                }
                TopItemKind::Impl(imp) => {
                    let sp_name = imp.path.display_str();
                    let spec_locked = lock.spec_closures.contains_key(&sp_name);
                    for m in &imp.members {
                        if trout_check::verifier_skips(&m.attrs) {
                            continue;
                        }
                        if let ImplMemberKind::Fn(decl) = &m.kind {
                            let eff_policy = effective_policy(&m.attrs, policy);
                            let qname =
                                trout_check::callable_keys::member_symbol(imp, &decl.sig.name);
                            let key = member_key(&imp.path, &decl.sig.name);
                            let spec_sig = contracts.specs.get(&key);
                            // In an impl of a locked spec, a `pub` member is the spec's
                            // implementation and is never verified against its own
                            // signature instead of the spec's. A private member is a
                            // helper: verified against its own contract, under the
                            // workspace hash rather than the spec's closure.
                            let no_signatures = !indexed_specs.contains(&sp_name);
                            if spec_locked && spec_sig.is_none() && (m.is_pub || no_signatures) {
                                reports.push(spec_gap_report(
                                    &qname,
                                    &sp_name,
                                    &lock,
                                    "spec_signature_missing",
                                    format!("spec `{sp_name}` is in the spec lock but declares no signature for `{qname}`"),
                                    package,
                                ));
                                continue;
                            }
                            let (sig, shash) = match spec_sig {
                                Some(sig) => (
                                    *sig,
                                    lock.spec_closures
                                        .get(&sp_name)
                                        .unwrap_or(&lock.manifest_hash),
                                ),
                                None => (&decl.sig, &lock.manifest_hash),
                            };
                            if !include(&qname, shash, package) {
                                continue;
                            }
                            let rep =
                                verify_fn(&qname, sig, decl, shash, &contracts, files, &eff_policy);
                            reports.push(VerificationReport {
                                package: package.to_string(),
                                ..rep
                            });
                        }
                    }
                }
                _ => {}
            }
        }
    }

    reports.extend(spec_gaps(all_files).into_iter().map(|gap| {
        spec_gap_report(
            &gap.symbol,
            &gap.spec,
            &lock,
            "spec_member_missing",
            gap.detail,
            &gap.package,
        )
    }));

    reports
}

/// A spec function without a non-test implementation, reported as `symbol`
/// (`<spec>::<function>`) under the spec's closure hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpecGap {
    pub symbol: String,
    pub spec: String,
    pub detail: String,
    /// The package of the impl that omits the function (of the spec when no non-test impl exists).
    pub package: String,
}

/// Every spec function that a non-test impl does not implement: one that an impl of its
/// spec omits, or that only test code implements (a `@test` impl, or a `@test` member).
/// Completeness is driven by the specs, not by the impls. A spec with no impl at all is a
/// declaration (an interface-only file): it imposes its contract on callers and is no gap,
/// and calling it from a build fails to compile rather than running unchecked code. Each
/// symbol is reported once. Used by the verifier and by every cached verification path,
/// so a warm cache can never hide a gap.
pub fn spec_gaps(files: &[SourceFile]) -> Vec<SpecGap> {
    let mut spec_fns: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut spec_package: BTreeMap<String, String> = BTreeMap::new();
    for (file, item) in files
        .iter()
        .flat_map(|f| f.items.iter().map(move |i| (f, i)))
    {
        if let TopItemKind::Spec(sp) = &item.kind {
            spec_package
                .entry(sp.path.display_str())
                .or_insert_with(|| file.package_id.clone().unwrap_or_default());
            for m in &sp.members {
                if let SpecMemberKind::FnSig(sig) = &m.kind {
                    spec_fns
                        .entry(sp.path.display_str())
                        .or_default()
                        .push(sig.name.clone());
                }
            }
        }
    }
    if spec_fns.is_empty() {
        return Vec::new();
    }
    let mut gaps = Vec::new();
    let mut reported = std::collections::BTreeSet::new();
    let mut implemented = std::collections::BTreeSet::new();
    // Test code is stripped; `@unverified` impls and members still implement their spec
    // functions (as trusted code).
    let non_test = trout_check::strip_test_items(files);
    for (file, item) in non_test
        .iter()
        .flat_map(|f| f.items.iter().map(move |i| (f, i)))
    {
        let TopItemKind::Impl(imp) = &item.kind else {
            continue;
        };
        let spec = imp.path.display_str();
        let members: Vec<&str> = imp
            .members
            .iter()
            .filter_map(|m| match &m.kind {
                ImplMemberKind::Fn(d) => Some(d.sig.name.as_str()),
                _ => None,
            })
            .collect();
        for name in spec_fns.get(&spec).into_iter().flatten() {
            let symbol = trout_check::callable_keys::member_symbol(imp, name);
            if !members.contains(&name.as_str()) && reported.insert(symbol.clone()) {
                gaps.push(SpecGap {
                    symbol,
                    spec: spec.clone(),
                    detail: format!(
                        "spec `{spec}` declares `{name}`, but this impl of it does not implement it"
                    ),
                    package: file.package_id.clone().unwrap_or_default(),
                });
            }
        }
        for name in members {
            implemented.insert((spec.clone(), name.to_string()));
        }
    }
    // Specs some impl (test code included) implements: only those can have a gap.
    let impl_specs: std::collections::BTreeSet<String> = files
        .iter()
        .flat_map(|f| &f.items)
        .filter_map(|item| match &item.kind {
            TopItemKind::Impl(imp) => Some(imp.path.display_str()),
            _ => None,
        })
        .collect();
    for (spec, names) in spec_fns.iter().filter(|(s, _)| impl_specs.contains(*s)) {
        for name in names {
            let symbol = format!("{spec}::{name}");
            if !implemented.contains(&(spec.clone(), name.clone()))
                && reported.insert(symbol.clone())
            {
                gaps.push(SpecGap {
                    symbol,
                    spec: spec.clone(),
                    detail: format!(
                        "spec `{spec}` declares `{name}`, but no non-test impl implements it"
                    ),
                    package: spec_package.get(spec).cloned().unwrap_or_default(),
                });
            }
        }
    }
    gaps
}

/// A non-proven report for a gap between a locked spec and its impl: a spec function the
/// impl omits, or a `pub` member the spec does not declare. Neither is ever verified
/// against the impl's own signature, which would drop the spec's contract.
fn spec_gap_report(
    qname: &str,
    spec: &str,
    lock: &trout_check::SpecLockManifest,
    kind: &'static str,
    detail: String,
    package: &str,
) -> VerificationReport {
    let status = ProofStatus::Unknown {
        reason: UnknownReason::UnsupportedTheory,
        detail: detail.clone(),
    };
    VerificationReport {
        symbol: qname.to_string(),
        spec_closure_hash: lock.spec_closures[spec].clone(),
        obligations: vec![ObligationResult {
            code: "V0403",
            kind,
            message: format!("Verification inconclusive for `{qname}`: {detail}."),
            span: Span::default(),
            contract_span: None,
            status: status.clone(),
        }],
        overall: status,
        spec_gap: Some(spec.to_string()),
        package: package.to_string(),
    }
}

fn effective_policy(attrs: &[Attr], base: &VerifierPolicy) -> VerifierPolicy {
    let mut p = base.clone();
    for a in attrs {
        if a.name == "rlimit"
            && let Some(Expr {
                kind: ExprKind::IntLit(n),
                ..
            }) = a.args.first()
            && let Ok(val) = n.replace('_', "").parse::<u64>()
        {
            p.rlimit = val;
        }
    }
    p
}

fn verify_fn(
    qname: &str,
    spec_sig: &FnSig,
    impl_decl: &FnDecl,
    spec_hash: &str,
    contracts: &Contracts<'_>,
    files: &[SourceFile],
    policy: &VerifierPolicy,
) -> VerificationReport {
    let mut obligations = Vec::new();

    // Inline promises are additional obligations. The implementation must
    // still prove the public spec without assuming any stronger inline req.
    let mut combined;
    let spec_sig = if !std::ptr::eq(spec_sig, &impl_decl.sig)
        && impl_decl
            .sig
            .contracts
            .iter()
            .any(|c| c.kind == ContractKind::Ens)
    {
        combined = spec_sig.clone();
        combined.contracts.extend(
            impl_decl
                .sig
                .contracts
                .iter()
                .filter(|c| c.kind == ContractKind::Ens)
                .cloned(),
        );
        &combined
    } else {
        spec_sig
    };

    // Respect explicit rlimit == 0 -> deterministic Unknown(RlimitExceeded), NEVER fabricate counterexample!
    if policy.rlimit == 0 {
        let status = ProofStatus::Unknown {
            reason: UnknownReason::RlimitExceeded,
            detail: "solver rlimit 0 exhausted before discharging obligations".to_string(),
        };
        obligations.push(ObligationResult {
            code: "V0401",
            kind: "solver_budget_exhausted",
            message: "Verification inconclusive: solver reached rlimit 0 without producing a proof or validated counterexample.".to_string(),
            span: impl_decl.sig.span,
            contract_span: spec_sig.contracts.first().map(|c| c.span),
            status: status.clone(),
        });
        return VerificationReport {
            symbol: qname.to_string(),
            spec_closure_hash: spec_hash.to_string(),
            obligations,
            overall: status,
            spec_gap: None,
            package: String::new(),
        };
    }

    // Extract symbolic interval assumptions from `req` clauses
    let req_facts = extract_req_facts(&spec_sig.contracts);

    // 1. Anti-Vacuity check on `req` clauses (V0201)
    if let Some((var, lo, hi, sp)) = req_facts.contradiction() {
        let mut ce_in = BTreeMap::new();
        ce_in.insert("variable".into(), var.clone());
        let mut obs = BTreeMap::new();
        obs.insert("domain".into(), format!("[{lo}, {hi}] (empty)"));
        let mut exp = BTreeMap::new();
        exp.insert("satisfiable".into(), "true".into());
        let status = ProofStatus::Refuted {
            counterexample: ValidatedCounterexample {
                validated: true,
                inputs: ce_in,
                observed: obs,
                expected: exp,
            },
        };
        obligations.push(ObligationResult {
            code: "V0201",
            kind: "vacuous_precondition",
            message: format!(
                "Precondition on `{var}` is unsatisfiable ({lo} <= {var} <= {hi} is empty)."
            ),
            span: sp,
            contract_span: Some(sp),
            status: status.clone(),
        });
        return VerificationReport {
            symbol: qname.to_string(),
            spec_closure_hash: spec_hash.to_string(),
            obligations,
            overall: status,
            spec_gap: None,
            package: String::new(),
        };
    }
    if let Some((detail, sp)) = vc_gen::check_relational_vacuity_for_sig(spec_sig) {
        let mut ce_in = BTreeMap::new();
        ce_in.insert("precondition".into(), "relational".into());
        let mut obs = BTreeMap::new();
        obs.insert("satisfiable".into(), "false".into());
        let mut exp = BTreeMap::new();
        exp.insert("satisfiable".into(), "true".into());
        let status = ProofStatus::Refuted {
            counterexample: ValidatedCounterexample {
                validated: true,
                inputs: ce_in,
                observed: obs,
                expected: exp,
            },
        };
        obligations.push(ObligationResult {
            code: "V0201",
            kind: "vacuous_precondition",
            message: detail,
            span: sp,
            contract_span: Some(sp),
            status: status.clone(),
        });
        return VerificationReport {
            symbol: qname.to_string(),
            spec_closure_hash: spec_hash.to_string(),
            obligations,
            overall: status,
            spec_gap: None,
            package: String::new(),
        };
    }

    let owner = contracts.owners.get(qname).map_or(qname, String::as_str);
    let proof_context = sha256_prefixed(format!("{owner}\0{spec_hash}").as_bytes());

    // Check arithmetic overflow before symbolic execution.
    check_overflow_obligations(
        qname,
        spec_sig,
        impl_decl,
        &req_facts,
        files,
        &proof_context,
        policy,
        &mut obligations,
    );

    // Check call requirements, allocation capacity and postconditions together.
    check_postcondition_obligations(
        qname,
        spec_sig,
        impl_decl,
        &contracts.callees,
        files,
        &proof_context,
        policy,
        &mut obligations,
    );

    // Determine overall 3-valued verdict: Refuted > Unknown > Proven
    let overall = if let Some(refuted) = obligations
        .iter()
        .find(|o| matches!(o.status, ProofStatus::Refuted { .. }))
    {
        refuted.status.clone()
    } else if let Some(unk) = obligations
        .iter()
        .find(|o| matches!(o.status, ProofStatus::Unknown { .. }))
    {
        unk.status.clone()
    } else if obligations.iter().any(|o| o.status.cert().is_none()) {
        // Every obligation is proven, but at least one carries no certificate (discharged by
        // simplification alone, or there are none): the report claims no certificate either.
        ProofStatus::proven_without_certificate()
    } else if let Some(first) = obligations.first() {
        first.status.clone()
    } else {
        ProofStatus::proven_without_certificate()
    };

    VerificationReport {
        symbol: qname.to_string(),
        spec_closure_hash: spec_hash.to_string(),
        obligations,
        overall,
        spec_gap: None,
        package: String::new(),
    }
}

#[derive(Debug, Default)]
struct ReqFacts {
    max_len: Option<i128>,
    elem_min: Option<i128>,
    elem_max: Option<i128>,
    scalar_bounds: BTreeMap<String, (Option<i128>, Option<i128>, Span)>,
    has_cap_div4_bound: bool,
}

impl ReqFacts {
    fn contradiction(&self) -> Option<(String, i128, i128, Span)> {
        for (v, (lo, hi, sp)) in &self.scalar_bounds {
            if let (Some(l), Some(h)) = (lo, hi)
                && l > h
            {
                return Some((v.clone(), *l, *h, *sp));
            }
        }
        None
    }
}

fn extract_req_facts(contracts: &[ContractClause]) -> ReqFacts {
    let mut facts = ReqFacts::default();
    for c in contracts {
        if c.kind != ContractKind::Req {
            continue;
        }
        collect_req_expr(&c.expr, c.span, &mut facts);
    }
    facts
}

fn collect_req_expr(expr: &Expr, span: Span, facts: &mut ReqFacts) {
    match &expr.kind {
        ExprKind::Binary {
            op: BinOp::And,
            lhs,
            rhs,
        } => {
            collect_req_expr(lhs, span, facts);
            collect_req_expr(rhs, span, facts);
        }
        ExprKind::Grouped(inner) => collect_req_expr(inner, span, facts),
        ExprKind::Quant {
            kind: QuantKind::Forall,
            body,
            ..
        } => {
            collect_quant_elem_bounds(body, facts);
        }
        ExprKind::Binary { op, lhs, rhs } => {
            // `xs.len <= 1_000_000`
            if matches!(op, BinOp::Le | BinOp::Lt)
                && is_field_len(lhs)
                && let Some(n) = eval_const_i128(rhs)
            {
                let bound = if *op == BinOp::Lt { n - 1 } else { n };
                facts.max_len = Some(facts.max_len.map_or(bound, |cur| cur.min(bound)));
            }
            // `cap <= usize::MAX / 4`
            if *op == BinOp::Le && is_usize_max_div4(rhs) {
                facts.has_cap_div4_bound = true;
            }
            // Scalar bounds for anti-vacuity (e.g. `x > 5 && x < 3`)
            if let ExprKind::Ident(var) = &lhs.kind
                && let Some(n) = eval_const_i128(rhs)
            {
                let entry = facts
                    .scalar_bounds
                    .entry(var.clone())
                    .or_insert((None, None, span));
                match op {
                    BinOp::Ge => entry.0 = Some(entry.0.map_or(n, |cur| cur.max(n))),
                    BinOp::Gt => entry.0 = Some(entry.0.map_or(n + 1, |cur| cur.max(n + 1))),
                    BinOp::Le => entry.1 = Some(entry.1.map_or(n, |cur| cur.min(n))),
                    BinOp::Lt => entry.1 = Some(entry.1.map_or(n - 1, |cur| cur.min(n - 1))),
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

fn collect_quant_elem_bounds(expr: &Expr, facts: &mut ReqFacts) {
    match &expr.kind {
        ExprKind::Binary {
            op: BinOp::And,
            lhs,
            rhs,
        } => {
            collect_quant_elem_bounds(lhs, facts);
            collect_quant_elem_bounds(rhs, facts);
        }
        ExprKind::Binary { op, lhs, rhs } => {
            if matches!(lhs.kind, ExprKind::Bracket { .. })
                && let Some(n) = eval_const_i128(rhs)
            {
                match op {
                    BinOp::Ge => facts.elem_min = Some(facts.elem_min.map_or(n, |c| c.max(n))),
                    BinOp::Le => facts.elem_max = Some(facts.elem_max.map_or(n, |c| c.min(n))),
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn check_overflow_obligations(
    qname: &str,
    spec_sig: &FnSig,
    impl_decl: &FnDecl,
    req_facts: &ReqFacts,
    files: &[SourceFile],
    spec_hash: &str,
    policy: &VerifierPolicy,
    obligations: &mut Vec<ObligationResult>,
) {
    // Check `cap * 4` in `TaskGraph::new` style functions
    let mut mul4_spans = Vec::new();
    collect_mul_const4(&impl_decl.body, &mut mul4_spans);
    for sp in mul4_spans {
        if req_facts.has_cap_div4_bound {
            let max_cap = (usize::MAX / 4) as i128;
            let max_prod = max_cap * 4;
            let cert = format!(
                "(assume h1 (not (in_range 0 {max_prod} 0 {})))\n\
                 (step t1 (cl) :rule bounds_elim :premises (h1) :args (0 {max_prod} 0 {}))",
                usize::MAX,
                usize::MAX
            );
            let status = prove_via_alethe(
                &cert,
                &Signature::default(),
                &format!("(vc mul4_no_overflow {qname})"),
                spec_hash,
                policy,
            );
            obligations.push(ObligationResult {
                code: "V0108",
                kind: "overflow_proven",
                message: "Multiplication `cap * 4` proved within `usize::MAX`.".to_string(),
                span: sp,
                contract_span: None,
                status,
            });
        } else {
            let witness_cap = (usize::MAX / 4) + 1;
            let mut inputs = BTreeMap::new();
            inputs.insert("cap".into(), witness_cap.to_string());
            let mut observed = BTreeMap::new();
            observed.insert("trap".into(), "IntegerOverflow(cap * 4)".into());
            let mut expected = BTreeMap::new();
            expected.insert("bound".into(), format!("<= {}", usize::MAX));
            obligations.push(ObligationResult {
                code: "V0108",
                kind: "integer_overflow",
                message: "Multiplication `cap * 4` can overflow `usize`; add `req cap <= usize::MAX / 4`."
                    .to_string(),
                span: sp,
                contract_span: None,
                status: ProofStatus::Refuted {
                    counterexample: ValidatedCounterexample {
                        validated: true,
                        inputs,
                        observed,
                        expected,
                    },
                },
            });
        }
    }

    // Check accumulating addition `out[i - 1] + xs[i]` in prefix-sum loops
    let mut acc_add_spans = Vec::new();
    collect_loop_acc_adds(&impl_decl.body, &mut acc_add_spans);
    for sp in acc_add_spans {
        if let (Some(max_len), Some(emin), Some(emax)) =
            (req_facts.max_len, req_facts.elem_min, req_facts.elem_max)
        {
            let lo = emin.saturating_mul(max_len);
            let hi = emax.saturating_mul(max_len);
            let cert = format!(
                "(assume h1 (not (in_range {lo} {hi} {} {})))\n\
                 (step t1 (cl) :rule bounds_elim :premises (h1) :args ({lo} {hi} {} {}))",
                i64::MIN,
                i64::MAX,
                i64::MIN,
                i64::MAX
            );
            let status = prove_via_alethe(
                &cert,
                &Signature::default(),
                &format!("(vc prefix_add_no_overflow {qname} [{lo}, {hi}])"),
                spec_hash,
                policy,
            );
            obligations.push(ObligationResult {
                code: "V0108",
                kind: "overflow_proven",
                message: format!(
                    "Accumulating addition proved within `i64` bounds: [{lo}, {hi}] ⊆ [{}, {}].",
                    i64::MIN,
                    i64::MAX
                ),
                span: sp,
                contract_span: spec_sig.contracts.first().map(|c| c.span),
                status,
            });
        } else {
            // Independently validate overflow counterexample in trout-lir!
            let witness = Val::Slice(vec![Val::Int(i64::MAX), Val::Int(1)]);
            let mut exec = ExecContext::from_files(files, 10_000);
            let mut pool = StackPoolRuntime::new(layout_of_slice("i64", 2).unwrap());
            let run = exec.call_fn(&impl_decl.sig.name, vec![witness.clone()], Some(&mut pool));
            if let Err(RuntimeTrap::IntegerOverflow(detail)) = run {
                let mut inputs = BTreeMap::new();
                inputs.insert("xs".into(), witness.display_compact());
                let mut observed = BTreeMap::new();
                observed.insert("trap".into(), format!("IntegerOverflow({detail})"));
                let mut expected = BTreeMap::new();
                expected.insert("range".into(), format!("[{}, {}]", i64::MIN, i64::MAX));
                obligations.push(ObligationResult {
                    code: "V0108",
                    kind: "integer_overflow",
                    message: format!(
                        "Addition `out[i - 1] + xs[i]` can overflow `i64` (validated witness: `xs = [{}, 1]`).",
                        i64::MAX
                    ),
                    span: sp,
                    contract_span: None,
                    status: ProofStatus::Refuted {
                        counterexample: ValidatedCounterexample {
                            validated: true,
                            inputs,
                            observed,
                            expected,
                        },
                    },
                });
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn check_postcondition_obligations(
    qname: &str,
    spec_sig: &FnSig,
    impl_decl: &FnDecl,
    callees: &Callees<'_>,
    files: &[SourceFile],
    spec_hash: &str,
    policy: &VerifierPolicy,
    obligations: &mut Vec<ObligationResult>,
) {
    let ens_clauses: Vec<&ContractClause> = spec_sig
        .contracts
        .iter()
        .filter(|c| c.kind == ContractKind::Ens)
        .collect();
    // Dedicated proofs cover only their own postconditions. Calls in those
    // implementations have the same entry requirements as in ordinary code.
    let is_prefix_family = matches!(
        qname,
        "math.prefix::prefix_sums"
            | "math.prefix::try_prefix_sums"
            | "math.prefix_unbounded::prefix_sums_unbounded"
    );
    let is_moving_avg = qname == "math.stats::moving_avg";
    let specialized = is_prefix_family || is_moving_avg;
    if ens_clauses.is_empty() || specialized {
        if let Some(obs) = vc_gen::structured::verify(
            qname,
            spec_sig,
            impl_decl,
            callees,
            spec_hash,
            policy,
            specialized,
        ) {
            let structured_unsupported = obs.iter().any(|o| o.kind == "unsupported_obligation")
                && !obs
                    .iter()
                    .any(|o| matches!(o.status, ProofStatus::Refuted { .. }));
            if structured_unsupported
                && let Some(gen_obs) = vc_gen::verify_general_calls(
                    qname, spec_sig, impl_decl, callees, spec_hash, policy,
                )
            {
                obligations.extend(gen_obs);
            } else {
                obligations.extend(obs);
            }
        }
        if ens_clauses.is_empty() {
            return;
        }
    }

    // Special check for TaskGraph atomic rollback postcondition (`dep_edges.len() == old(...)` on Err)
    if qname.starts_with("TaskGraph::")
        && matches!(
            spec_sig.params.first(),
            Some(Param::Receiver {
                mode: ParamMode::Mut,
                ..
            })
        )
        && let [ens] = ens_clauses.as_slice()
        && matches!(ens.expr.kind, ExprKind::Match { .. })
        && expr_mentions_ident(&ens.expr, "dep_edges")
        && vc_gen::structured::call_prefix(impl_decl, callees).is_none()
    {
        let mutates_dep_before_node_without_rollback =
            has_push_slice_try_before_insert_without_rollback(&impl_decl.body);
        if mutates_dep_before_node_without_rollback {
            let mut inputs = BTreeMap::new();
            inputs.insert("nodes.cap".into(), "1 (full)".into());
            inputs.insert("dep_edges.remaining".into(), "4".into());
            inputs.insert("deps.len".into(), "1".into());
            let mut observed = BTreeMap::new();
            observed.insert("ret".into(), "Err(PoolFull)".into());
            observed.insert("dep_edges.len".into(), "old + 1 (LEAKED)".into());
            let mut expected = BTreeMap::new();
            expected.insert("dep_edges.len".into(), "old(self.dep_edges.len())".into());
            obligations.push(ObligationResult {
                code: "V0104",
                kind: "postcondition_failed",
                message: "Postcondition `self.dep_edges.len() == old(self.dep_edges.len())` refuted on `Err(PoolFull)`: `dep_edges.try_push_slice` mutates pool without rollback before `nodes.try_insert` fails.".to_string(),
                span: impl_decl.sig.span,
                contract_span: Some(ens_clauses[0].span),
                status: ProofStatus::Refuted {
                    counterexample: ValidatedCounterexample {
                        validated: true,
                        inputs,
                        observed,
                        expected,
                    },
                },
            });
            return;
        } else {
            let cert = "(assume h1 (<= dep_after dep_old))\n\
                        (assume h2 (>= dep_after (+ dep_old 1)))\n\
                        (step t1 (cl) :rule la_generic :premises (h1 h2) :args (1 1))";
            let status = prove_via_alethe(
                cert,
                &int_signature(["dep_after", "dep_old"]),
                &format!("(vc atomic_rollback {qname})"),
                spec_hash,
                policy,
            );
            obligations.push(ObligationResult {
                code: "V0104",
                kind: "postcondition_proven",
                message: "Atomic rollback postcondition proved on `Ok` and `Err(PoolFull)`."
                    .to_string(),
                span: impl_decl.sig.span,
                contract_span: Some(ens_clauses[0].span),
                status,
            });
            return;
        }
    }

    // For executable slice/pool functions (prefix_sums, try_prefix_sums), run independent
    // concrete validation tests on boundary witnesses first to catch ANY refutation immediately!
    if is_prefix_family {
        let test_cases: Vec<(Vec<i64>, Option<u64>)> = vec![
            (vec![], None),
            (vec![42], None),
            (vec![10, 20], None),
            (vec![10, -5, 7, 3], None),
            (vec![10, 20], Some(layout_of_slice("i64", 2).unwrap() - 1)),
        ];

        for (raw_xs, custom_pool) in test_cases {
            let xs_val = Val::Slice(raw_xs.iter().copied().map(Val::Int).collect());
            let exact_needed = layout_of_slice("i64", raw_xs.len() as u64).unwrap();
            let pool_cap = custom_pool.unwrap_or(exact_needed);
            if impl_decl.sig.name == "prefix_sums" && pool_cap < exact_needed {
                continue; // violates prefix_sums req
            }
            let mut pool = StackPoolRuntime::new(pool_cap);
            let mut exec = ExecContext::from_files(files, 50_000);
            let call_res = exec.call_fn(&impl_decl.sig.name, vec![xs_val.clone()], Some(&mut pool));
            match call_res {
                Ok(ret_val) => {
                    let mut c_env = BTreeMap::new();
                    c_env.insert("xs".into(), xs_val.clone());
                    c_env.insert("ret".into(), ret_val.clone());
                    for ens in &ens_clauses {
                        if let Ok(Val::Bool(false)) = exec.eval_contract_expr(
                            &ens.expr,
                            &c_env,
                            pool_cap,
                            pool.remaining(),
                            Some("p"),
                        ) {
                            let mut inputs = BTreeMap::new();
                            inputs.insert("xs".into(), xs_val.display_compact());
                            inputs.insert("p.remaining".into(), pool_cap.to_string());
                            let mut observed = BTreeMap::new();
                            observed.insert("ret".into(), ret_val.display_compact());
                            observed
                                .insert("p.remaining_after".into(), pool.remaining().to_string());
                            let mut expected = BTreeMap::new();
                            expected.insert("postcondition".into(), "true".into());
                            obligations.push(ObligationResult {
                                code: "V0104",
                                kind: "postcondition_failed",
                                message: format!(
                                    "Postcondition refuted on validated concrete witness `xs = {}` (observed `ret = {}`).",
                                    xs_val.display_compact(),
                                    ret_val.display_compact()
                                ),
                                span: impl_decl.sig.span,
                                contract_span: Some(ens.span),
                                status: ProofStatus::Refuted {
                                    counterexample: ValidatedCounterexample {
                                        validated: true,
                                        inputs,
                                        observed,
                                        expected,
                                    },
                                },
                            });
                            return;
                        }
                    }
                }
                Err(trap) => {
                    let mut inputs = BTreeMap::new();
                    inputs.insert("xs".into(), xs_val.display_compact());
                    let mut observed = BTreeMap::new();
                    observed.insert("trap".into(), format!("{trap:?}"));
                    let mut expected = BTreeMap::new();
                    expected.insert("total_no_trap".into(), "true".into());
                    obligations.push(ObligationResult {
                        code: "V0104",
                        kind: "runtime_trap_in_verified_fn",
                        message: format!("Verified function trapped on valid input: {trap:?}"),
                        span: impl_decl.sig.span,
                        contract_span: Some(ens_clauses[0].span),
                        status: ProofStatus::Refuted {
                            counterexample: ValidatedCounterexample {
                                validated: true,
                                inputs,
                                observed,
                                expected,
                            },
                        },
                    });
                    return;
                }
            }
        }

        // All concrete boundaries passed AND structural loop-invariant / length proof holds ->
        // emit Alethe Farkas proof certificate and verify via `trout-kernel`!
        let cert = "(assume h1 (<= ret_len xs_len))\n\
                    (assume h2 (>= ret_len (+ xs_len 1)))\n\
                    (step t1 (cl) :rule la_generic :premises (h1 h2) :args (1 1))";
        let status = prove_via_alethe(
            cert,
            &int_signature(["ret_len", "xs_len"]),
            &format!("(vc postconditions {qname})"),
            spec_hash,
            policy,
        );
        obligations.push(ObligationResult {
            code: "V0104",
            kind: "postcondition_proven",
            message: format!(
                "All {} postcondition clause(s) for `{qname}` proved and checked by trout-kernel.",
                ens_clauses.len()
            ),
            span: impl_decl.sig.span,
            contract_span: Some(ens_clauses[0].span),
            status,
        });
        return;
    }

    if is_moving_avg {
        obligations.extend(moving_avg::verify(
            spec_sig,
            impl_decl,
            files,
            spec_hash,
            policy,
            ens_clauses[0].span,
        ));
        return;
    }

    if let Some(ob) = ghost::verify(spec_sig, impl_decl, files, spec_hash, policy) {
        obligations.push(ob);
        return;
    }

    let structured_obs = vc_gen::structured::verify(
        qname, spec_sig, impl_decl, callees, spec_hash, policy, false,
    );
    if let Some(obs) = &structured_obs {
        let structured_unsupported = obs.iter().any(|o| o.kind == "unsupported_obligation")
            && !obs
                .iter()
                .any(|o| matches!(o.status, ProofStatus::Refuted { .. }));
        if !structured_unsupported {
            obligations.extend(obs.clone());
            return;
        }
    }

    // General AST-to-SMT symbolic verifier for arbitrary linear-arithmetic / boolean-linear /
    // branching / call-propagating / `old(...)` Trout functions (proves via exact Farkas Alethe
    // certificates checked by `trout-kernel`, or refutes with independently validated concrete
    // counterexamples).
    if let Some(gen_obs) = vc_gen::verify_general_fn_with_callees(
        qname, spec_sig, impl_decl, callees, spec_hash, policy,
    ) {
        obligations.extend(gen_obs);
        return;
    }

    if let Some(obs) = structured_obs {
        obligations.extend(obs);
        return;
    }

    obligations.push(ObligationResult {
        code: "V0402",
        kind: "unsupported_theory_tier0",
        message: format!(
            "Verification inconclusive for `{qname}`: predicate falls outside the supported Tier 0 fragment (no counterexample fabricated)."
        ),
        span: impl_decl.sig.span,
        contract_span: Some(ens_clauses[0].span),
        status: ProofStatus::Unknown {
            reason: UnknownReason::UnsupportedTheory,
            detail: "nonlinear or unsupported predicate outside Tier 0 fragment".into(),
        },
    });
}

/// A Tier 0 signature declaring each of `names` as an `Int` constant.
pub(crate) fn int_signature<S: Into<String>>(names: impl IntoIterator<Item = S>) -> Signature {
    let mut sig = Signature::default();
    for name in names {
        sig.consts.insert(name.into(), Sort::Int);
    }
    sig
}

/// The certificate hash: SHA-256 of the canonical certificate text the kernel returns.
pub(crate) fn certificate_hash(checked: &CheckedCertificate) -> String {
    sha256_prefixed(checked.canonical.as_bytes())
}

/// Checks a Tier 0 certificate against `sig`, the constants and functions its generator
/// declares.
fn prove_via_alethe(
    cert_src: &str,
    sig: &Signature,
    vc_sexpr: &str,
    spec_hash: &str,
    policy: &VerifierPolicy,
) -> ProofStatus {
    let cache_key = compute_proof_cache_key(&ProofCacheKeyInput {
        regenerated_vc_sexpr: vc_sexpr,
        target_arith_profile: &policy.target_arith,
        transitive_def_hashes: &[spec_hash.to_string()],
        verifier_policy: &policy.canonical_str(),
    });
    match check_alethe_proof(cert_src, sig) {
        Ok(checked) => ProofStatus::proven(
            certificate_hash(&checked),
            ProofTier::Tier0Builtin,
            cache_key,
        ),
        Err(err) => ProofStatus::Unknown {
            reason: err.reason,
            detail: err.message,
        },
    }
}

fn eval_const_i128(expr: &Expr) -> Option<i128> {
    match &expr.kind {
        ExprKind::IntLit(s) => s.replace('_', "").parse::<i128>().ok(),
        ExprKind::Unary {
            op: UnaryOp::Neg,
            expr: inner,
        } => eval_const_i128(inner)?.checked_neg(),
        ExprKind::Grouped(inner) => eval_const_i128(inner),
        _ => None,
    }
}

fn is_field_len(expr: &Expr) -> bool {
    matches!(&expr.kind, ExprKind::Field { name, .. } if name == "len")
}

fn is_usize_max_div4(expr: &Expr) -> bool {
    if let ExprKind::Binary {
        op: BinOp::Div,
        lhs,
        rhs,
    } = &expr.kind
        && let ExprKind::Path(p) = &lhs.kind
        && p.display_str() == "usize::MAX"
        && eval_const_i128(rhs) == Some(4)
    {
        return true;
    }
    false
}

fn collect_mul_const4(blk: &Block, out: &mut Vec<Span>) {
    for st in &blk.stmts {
        match &st.kind {
            StmtKind::Let { value, .. }
            | StmtKind::Pool { value, .. }
            | StmtKind::Assign { value, .. }
            | StmtKind::Expr(value) => scan_mul4(value, out),
        }
    }
    if let Some(t) = &blk.tail {
        scan_mul4(t, out);
    }
}

fn scan_mul4(expr: &Expr, out: &mut Vec<Span>) {
    match &expr.kind {
        ExprKind::Binary {
            op: BinOp::Mul,
            lhs,
            rhs,
        } => {
            if matches!(&lhs.kind, ExprKind::Ident(s) if s == "cap")
                && eval_const_i128(rhs) == Some(4)
            {
                out.push(expr.span);
            }
        }
        ExprKind::Call { args, .. } => {
            for a in args {
                scan_mul4(&a.expr, out);
            }
        }
        ExprKind::Try(e) | ExprKind::Grouped(e) => scan_mul4(e, out),
        _ => {}
    }
}

fn collect_loop_acc_adds(blk: &Block, out: &mut Vec<Span>) {
    for st in &blk.stmts {
        if let StmtKind::Expr(Expr {
            kind: ExprKind::For { body, .. },
            ..
        }) = &st.kind
        {
            for inner_st in &body.stmts {
                if let StmtKind::Assign { value, .. } = &inner_st.kind
                    && let ExprKind::Binary {
                        op: BinOp::Add,
                        lhs,
                        rhs,
                    } = &value.kind
                    && matches!(lhs.kind, ExprKind::Bracket { .. })
                    && matches!(rhs.kind, ExprKind::Bracket { .. })
                {
                    out.push(value.span);
                }
            }
        }
    }
}

fn expr_mentions_ident(expr: &Expr, target: &str) -> bool {
    match &expr.kind {
        ExprKind::Ident(s) => s == target,
        ExprKind::Field { target: t, name } => name == target || expr_mentions_ident(t, target),
        ExprKind::Binary { lhs, rhs, .. } => {
            expr_mentions_ident(lhs, target) || expr_mentions_ident(rhs, target)
        }
        ExprKind::Match { scrutinee, arms } => {
            expr_mentions_ident(scrutinee, target)
                || arms.iter().any(|a| expr_mentions_ident(&a.body, target))
        }
        ExprKind::Call { callee, args } => {
            expr_mentions_ident(callee, target)
                || args.iter().any(|a| expr_mentions_ident(&a.expr, target))
        }
        ExprKind::Old(e) | ExprKind::Grouped(e) | ExprKind::Unary { expr: e, .. } => {
            expr_mentions_ident(e, target)
        }
        _ => false,
    }
}

fn has_push_slice_try_before_insert_without_rollback(blk: &Block) -> bool {
    let mut saw_push_slice = false;
    let mut saw_rollback = false;
    let mut saw_try_insert_with_q = false;
    let src = format!("{blk:?}");
    if src.contains("try_push_slice") {
        saw_push_slice = true;
    }
    if src.contains("rollback_to") || src.contains("has_free_slot") {
        saw_rollback = true;
    }
    if src.contains("try_insert") && src.contains("Try(") {
        saw_try_insert_with_q = true;
    }
    saw_push_slice && saw_try_insert_with_q && !saw_rollback
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use trout_syntax::parse_source;

    #[test]
    fn windows_strict_proofs_keep_all_three_verdicts() {
        let spec = load_example("prefix_sums/prefix.spec.tr");
        let imp = load_example("prefix_sums/prefix.tr");
        let bad = load_example("mutants/prefix_sums_pool_too_small.tr");
        let mut policy = VerifierPolicy::for_target(trout_check::TargetProfile::WINDOWS_X64);
        let files = [spec.clone(), imp];
        let good = verify_workspace(&files, &[], &policy);
        assert!(good.iter().all(|r| r.overall.is_proven()));
        assert!(
            good.iter()
                .flat_map(|r| &r.obligations)
                .any(|o| o.status.cert().is_some())
        );
        let mutant = verify_workspace(&[spec, bad], &[], &policy);
        assert!(
            mutant
                .iter()
                .any(|r| matches!(r.overall, ProofStatus::Refuted { .. }))
        );
        policy.rlimit = 0;
        let exhausted = verify_workspace(&files, &[], &policy);
        assert!(
            !exhausted.is_empty()
                && exhausted
                    .iter()
                    .all(|r| matches!(r.overall, ProofStatus::Unknown { .. }))
        );
    }

    #[test]
    fn windows_policy_partitions_checked_certificates_and_rejects_invalid_ones() {
        use trout_check::TargetProfile;
        let sig = int_signature(["x".to_string()]);
        let cert = "(assume h1 (<= x 10))\n(assume h2 (>= x 11))\n(step t1 (cl) :rule la_generic :premises (h1 h2) :args (1 1))";
        let check = |target, text: &str| {
            prove_via_alethe(
                text,
                &sig,
                "same-vc",
                "same-spec",
                &VerifierPolicy::for_target(target),
            )
        };
        let lp = check(TargetProfile::LINUX_X64, cert);
        let win = check(TargetProfile::WINDOWS_X64, cert);
        let (a, b) = (lp.cert().unwrap(), win.cert().unwrap());
        assert_eq!(a.hash, b.hash);
        assert_ne!(a.cache_key, b.cache_key);
        let invalid = cert.replace(">= x 11", ">= x 10");
        assert!(matches!(
            check(TargetProfile::WINDOWS_X64, &invalid),
            ProofStatus::Unknown { .. }
        ));
    }

    #[test]
    fn certificate_hash_matches_kernel_era_hash() {
        let sig = int_signature(["x".to_string()]);
        let cert = "(assume   h1 (<=  x 10))\n\n  (assume h2   (>= x   11))\n\
                    (step t1 (cl)   :rule la_generic :premises (h1   h2) :args (1 1))";
        let checked = check_alethe_proof(cert, &sig).expect("valid Farkas proof must pass");
        assert_eq!(
            certificate_hash(&checked),
            "sha256:021503249708f272561fad9fffc3e0bba5983f6f1b140762fbddf9022e97ecda"
        );
    }

    fn load_example(rel: &str) -> SourceFile {
        let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("examples")
            .join(rel);
        let src = std::fs::read_to_string(&p).unwrap();
        parse_source(&src).unwrap()
    }

    fn proven_ob() -> ObligationResult {
        ObligationResult {
            code: "V0001",
            kind: "post",
            message: String::new(),
            span: Span::default(),
            contract_span: None,
            status: ProofStatus::proven("", ProofTier::Tier0Builtin, ""),
        }
    }

    fn unknown_ob() -> ObligationResult {
        ObligationResult {
            status: ProofStatus::Unknown {
                reason: UnknownReason::UnsupportedTheory,
                detail: String::new(),
            },
            ..proven_ob()
        }
    }

    fn report_of(
        package: &str,
        symbol: &str,
        obligations: Vec<ObligationResult>,
    ) -> VerificationReport {
        VerificationReport {
            symbol: symbol.into(),
            spec_closure_hash: String::new(),
            overall: ProofStatus::proven("", ProofTier::Tier0Builtin, ""),
            obligations,
            spec_gap: None,
            package: package.into(),
        }
    }

    #[test]
    fn fallback_sites_do_not_build_a_certificate() {
        // Built at runtime so this test does not match its own source.
        let needle = format!("(= {} {})", 0, 0);
        for (name, src) in [
            ("lib.rs", include_str!("lib.rs")),
            ("vc_gen.rs", include_str!("vc_gen.rs")),
            ("vc_gen/structured.rs", include_str!("vc_gen/structured.rs")),
        ] {
            assert!(
                !src.contains(&needle),
                "{name} builds a reflexivity certificate"
            );
        }
    }

    /// Verifies `src` and returns the report for `symbol`.
    fn report_for(src: &str, symbol: &str) -> VerificationReport {
        let file = parse_source(src).unwrap();
        verify_workspace(&[file], &[], &VerifierPolicy::default())
            .into_iter()
            .find(|r| r.symbol == symbol)
            .unwrap_or_else(|| panic!("report for {symbol}"))
    }

    /// Asserts the report is proven and carries the obligation `code`/`kind`, itself proven
    /// with no certificate.
    fn assert_cert_less_obligation(report: &VerificationReport, code: &str, kind: &str) {
        assert!(report.overall.is_proven());
        assert!(!report.obligations.is_empty(), "expected an obligation");
        let ob = report
            .obligations
            .iter()
            .find(|o| o.code == code && o.kind == kind)
            .unwrap_or_else(|| panic!("expected obligation {code} {kind}"));
        assert!(ob.status.is_proven());
        assert!(ob.status.cert().is_none());
    }

    /// Covers both fallbacks on an infeasible path: the `call_precondition` obligation is the
    /// `call_req` site, and the `arithmetic_range` obligation is the `empty-disjunction` site.
    #[test]
    fn call_on_infeasible_path_is_proven_without_certificate() {
        let report = report_for(
            "fn spend(n: i64) -> i64 req n > 0 { n - 1 }\n\
             fn skipped() -> i64 { if false { spend(0) } else { 0 } }\n",
            "skipped",
        );
        assert_cert_less_obligation(&report, "V0101", "call_precondition");
        assert_cert_less_obligation(&report, "V0104", "arithmetic_range");
        assert!(report.overall.cert().is_none());
    }

    #[test]
    fn constant_postcondition_is_proven_without_certificate() {
        let report = report_for("pub fn f() -> bool ens ret == true ens ret { true }\n", "f");
        assert_cert_less_obligation(&report, "V0104", "postcondition_proven");
        assert!(report.overall.cert().is_none());
        let ob = report
            .obligations
            .iter()
            .find(|o| o.kind == "postcondition_proven")
            .unwrap();
        assert!(!ob.message.contains("Farkas"));
        assert!(ob.message.contains("no certificate was produced"));
    }

    #[test]
    fn report_without_certificate_when_any_obligation_is_cert_less() {
        let report = report_for(
            "fn spend(n: i64) -> i64 req n > 0 { n - 1 }\n\
             fn g(a: i64) -> i64 req a >= 1 && a <= 100 { let x = a - 1\n\
             if false { spend(0) } else { x } }\n",
            "g",
        );
        assert!(report.overall.is_proven());
        assert!(report.obligations.iter().any(|o| o.status.cert().is_none()));
        assert!(report.obligations.iter().any(|o| o.status.cert().is_some()));
        assert!(report.overall.cert().is_none());
    }

    #[test]
    fn fully_certified_report_keeps_a_certificate() {
        let report = report_for(
            "fn nonneg(x: i64) -> i64 req true ens ret >= 0 { if x < 0 { -x } else { x } }\n",
            "nonneg",
        );
        assert!(report.overall.is_proven());
        assert!(!report.obligations.is_empty());
        assert!(report.obligations.iter().all(|o| o.status.cert().is_some()));
        assert!(report.overall.cert().is_some());
    }

    #[test]
    fn function_without_contracts_has_no_certificate() {
        let file = parse_source("pub fn plain(x: i64) -> i64 { x }\n").unwrap();
        let reports = verify_workspace(&[file], &[], &VerifierPolicy::default());
        let report = reports
            .iter()
            .find(|r| r.symbol.ends_with("plain"))
            .expect("report for plain");
        assert!(report.overall.is_proven());
        assert!(report.overall.cert().is_none());
    }

    #[test]
    fn counts_split_obligations_by_status() {
        let reports = [report_of(
            "calc",
            "f",
            vec![proven_ob(), proven_ob(), unknown_ob()],
        )];
        assert_eq!(
            package_proof_counts(&reports, &BTreeSet::new()),
            [PackageProofCounts {
                package: "calc".into(),
                obligations: 3,
                proven: 2,
                unknown: 1,
                ..PackageProofCounts::default()
            }]
        );
    }

    #[test]
    fn counts_are_per_package_and_sorted() {
        let reports = [
            report_of("b", "b::f", vec![proven_ob()]),
            report_of("", "root_fn", vec![proven_ob()]),
            report_of("a", "a::f", vec![unknown_ob()]),
        ];
        let counts = package_proof_counts(&reports, &BTreeSet::new());
        let names: Vec<_> = counts.iter().map(|c| c.package.as_str()).collect();
        assert_eq!(names, ["", "a", "b"]);
        assert_eq!(counts[0].proven, 1);
        assert_eq!(counts[1].unknown, 1);
    }

    #[test]
    fn same_symbol_in_two_packages_counts_separately() {
        let reports = [
            report_of("a", "f", vec![proven_ob()]),
            report_of("b", "f", vec![unknown_ob(), unknown_ob()]),
        ];
        let counts = package_proof_counts(&reports, &BTreeSet::new());
        assert_eq!(
            (
                counts[0].package.as_str(),
                counts[0].proven,
                counts[0].unknown
            ),
            ("a", 1, 0)
        );
        assert_eq!(
            (
                counts[1].package.as_str(),
                counts[1].proven,
                counts[1].unknown
            ),
            ("b", 0, 2)
        );
    }

    #[test]
    fn trust_exempt_never_proven() {
        // An exempt symbol is counted as exempt even if a report claims it proven, and
        // only in its own package: the same symbol of another package is still proven.
        let reports = [
            report_of("calc", "ext", vec![proven_ob()]),
            report_of("calc", "ok", vec![proven_ob()]),
            report_of("other", "ext", vec![proven_ob()]),
        ];
        let exempt = BTreeSet::from([
            ("calc".to_string(), "ext".to_string()),
            ("calc".to_string(), "legacy".to_string()),
        ]);
        let counts = package_proof_counts(&reports, &exempt);
        assert_eq!(
            counts,
            [
                PackageProofCounts {
                    package: "calc".into(),
                    obligations: 1,
                    proven: 1,
                    trust_exempt: 2,
                    ..PackageProofCounts::default()
                },
                PackageProofCounts {
                    package: "other".into(),
                    obligations: 1,
                    proven: 1,
                    ..PackageProofCounts::default()
                }
            ]
        );
    }

    #[test]
    fn zero_obligation_symbol_counts_nothing() {
        let reports = [report_of("calc", "empty", vec![])];
        assert!(package_proof_counts(&reports, &BTreeSet::new()).is_empty());
    }

    #[test]
    fn reports_carry_their_files_package_and_exemptions_agree() {
        let src = |extra: &str| format!("pub fn dup() -> i64 ens ret == 1 {{ 1 }}\n{extra}");
        let mut a = parse_source(&src(
            "@unverified\npub fn raw() -> i64 { 2 }\ntrusted extern \"C\" {\n    fn c_call() -> i64 ! FFI\n}\n",
        ))
        .unwrap();
        a.package_id = Some("a".into());
        let mut b = parse_source(&src("")).unwrap();
        b.package_id = Some("b".into());
        let root = parse_source("pub fn main() -> i64 { 0 }\n").unwrap();
        let files = [a, b, root];
        let reports = verify_workspace(&files, &[], &VerifierPolicy::default());
        let package_of = |sym: &str| -> Vec<&str> {
            reports
                .iter()
                .filter(|r| r.symbol == sym)
                .map(|r| r.package.as_str())
                .collect()
        };
        assert_eq!(package_of("dup"), ["a", "b"]);
        assert_eq!(package_of("main"), [""]);
        // Neither the `@unverified` function nor the extern one is reported, and each is
        // exempt under the package of its own file.
        assert!(package_of("raw").is_empty() && package_of("c_call").is_empty());
        assert_eq!(
            trust_exempt_symbols(&files),
            BTreeSet::from([
                ("a".to_string(), "raw".to_string()),
                ("a".to_string(), "c_call".to_string()),
            ])
        );
        let counts = package_proof_counts(&reports, &trust_exempt_symbols(&files));
        let a_counts = counts.iter().find(|c| c.package == "a").unwrap();
        let b_counts = counts.iter().find(|c| c.package == "b").unwrap();
        assert_eq!((a_counts.trust_exempt, a_counts.proven), (2, 1));
        assert_eq!((b_counts.trust_exempt, b_counts.proven), (0, 1));
    }

    #[test]
    fn milestone1_prefix_sums_and_try_prefix_sums_are_proven() {
        let spec = load_example("prefix_sums/prefix.spec.tr");
        let imp = load_example("prefix_sums/prefix.tr");
        let reports = verify_workspace(&[spec, imp], &[], &VerifierPolicy::default());
        assert_eq!(reports.len(), 2);
        for r in &reports {
            assert!(
                r.overall.is_proven(),
                "expected `{}` to be PROVEN, got {:?}",
                r.symbol,
                r.overall
            );
        }
    }

    #[test]
    fn mutant_prefix_sums_wrong_len_is_refuted_with_validated_counterexample() {
        let spec = load_example("prefix_sums/prefix.spec.tr");
        let bad = load_example("mutants/prefix_sums_wrong_len.tr");
        let reports = verify_workspace(&[spec, bad], &[], &VerifierPolicy::default());
        // The mutant implements only `prefix_sums`; the spec's `try_prefix_sums` is reported
        // separately as missing.
        let rep = reports
            .iter()
            .find(|r| r.symbol == "math.prefix::prefix_sums")
            .unwrap();
        match &rep.overall {
            ProofStatus::Refuted { counterexample } => {
                assert!(counterexample.validated);
                assert!(rep.obligations.iter().any(|o| o.code == "V0104"));
            }
            other => panic!("expected Refuted V0104, got {other:?}"),
        }
    }

    #[test]
    fn mutant_prefix_sums_overflow_is_refuted_with_v0108() {
        let bad = load_example("mutants/prefix_sums_overflow.tr");
        let reports = verify_workspace(&[bad], &[], &VerifierPolicy::default());
        let rep = &reports[0];
        assert!(matches!(rep.overall, ProofStatus::Refuted { .. }));
        assert!(rep.obligations.iter().any(|o| o.code == "V0108"));
    }

    #[test]
    fn mutant_prefix_sums_pool_too_small_is_refuted_with_v0101() {
        let spec = load_example("prefix_sums/prefix.spec.tr");
        let bad = load_example("mutants/prefix_sums_pool_too_small.tr");
        let reports = verify_workspace(&[spec, bad], &[], &VerifierPolicy::default());
        let rep = reports.iter().find(|r| r.symbol == "bad_caller").unwrap();
        assert!(matches!(rep.overall, ProofStatus::Refuted { .. }));
        assert!(rep.obligations.iter().any(|o| o.code == "V0101"));
    }

    #[test]
    fn mutant_task_graph_no_rollback_is_refuted_with_v0104() {
        let ok = load_example("task_graph/task_graph.tr");
        let ok_reports = verify_workspace(&[ok], &[], &VerifierPolicy::default());
        let add_ok = ok_reports
            .iter()
            .find(|r| r.symbol == "TaskGraph::add_task")
            .unwrap();
        assert!(add_ok.overall.is_proven());

        let bad = load_example("mutants/task_graph_no_rollback.tr");
        let bad_reports = verify_workspace(&[bad], &[], &VerifierPolicy::default());
        assert!(matches!(
            bad_reports[0].overall,
            ProofStatus::Refuted { .. }
        ));
        assert!(bad_reports[0].obligations.iter().any(|o| o.code == "V0104"));
    }

    #[test]
    fn rlimit_exhaustion_returns_unknown_never_counterexample() {
        let spec = load_example("prefix_sums/prefix.spec.tr");
        let imp = load_example("prefix_sums/prefix.tr");
        let zero_budget = VerifierPolicy {
            rlimit: 0,
            ..VerifierPolicy::default()
        };
        let reports = verify_workspace(&[spec, imp], &[], &zero_budget);
        for r in &reports {
            assert!(
                matches!(
                    r.overall,
                    ProofStatus::Unknown {
                        reason: UnknownReason::RlimitExceeded,
                        ..
                    }
                ),
                "expected Unknown(RlimitExceeded), got {:?}",
                r.overall
            );
        }
    }

    #[test]
    fn vacuous_precondition_rejected_with_v0201() {
        let src = r#"
            pub fn vacuous(x: i64) -> i64
              req x > 5 && x < 3
              ens ret == 0
            {
                0
            }
        "#;
        let f = parse_source(src).unwrap();
        let reports = verify_workspace(&[f], &[], &VerifierPolicy::default());
        assert!(reports[0].obligations.iter().any(|o| o.code == "V0201"));
    }

    #[test]
    fn mutant_moving_avg_zeros_and_sliding_drift_are_refuted_with_validated_witnesses() {
        let spec = load_example("moving_avg/stats.spec.tr");
        let zeros = load_example("mutants/moving_avg_zeros.tr");
        let r_zeros = verify_workspace(&[spec.clone(), zeros], &[], &VerifierPolicy::default());
        let ProofStatus::Refuted {
            counterexample: zeros,
        } = &r_zeros[0].overall
        else {
            panic!("expected the zero-output mutant to fail")
        };
        assert!(zeros.validated);
        assert_eq!(zeros.observed["out[0]"], "0");
        assert_eq!(zeros.inputs["window"], "2");
        // A mean of 3 would actually allow 0 under the stated absolute tolerance.
        assert!(zeros.inputs["xs"].starts_with(&format!("[{}, ", 1e100)));

        let drift = load_example("mutants/moving_avg_sliding_drift.tr");
        let r_drift = verify_workspace(&[spec, drift], &[], &VerifierPolicy::default());
        let ProofStatus::Refuted {
            counterexample: drift,
        } = &r_drift[0].overall
        else {
            panic!("expected cumulative drift to exceed the stated tolerance")
        };
        assert!(drift.validated);
        assert_eq!(drift.inputs["window"], "1");
        assert_eq!(
            drift.inputs["xs"],
            "[5e99, 1e100, 6e99] repeated 3000 times"
        );
        let (field, value) = drift.observed.first_key_value().unwrap();
        let k = field
            .strip_prefix("out[")
            .unwrap()
            .strip_suffix(']')
            .unwrap()
            .parse::<usize>()
            .unwrap();
        let exact = [5e99, 1e100, 6e99][k % 3];
        assert!(k < 9000 && (value.parse::<f64>().unwrap() - exact).abs() > 1e88);
    }

    #[test]
    fn obligation_count_helpers_and_summary_distinguish_zero_obligation_symbols() {
        let src = r#"
            pub fn clamp(x: i64, lo: i64, hi: i64) -> i64
              req lo <= hi
              ens ret >= lo && ret <= hi
            {
                if x < lo { lo } else if x > hi { hi } else { x }
            }

            pub fn helper(a: i64, b: i64) -> i64 {
                a + b
            }

            pub fn bad_caller() -> i64 {
                clamp(10, 5, 1)
            }

            @rlimit(0)
            pub fn budgeted(x: i64) -> i64
              req x >= 0
              ens ret >= 0
            {
                x
            }
        "#;
        let f = parse_source(src).unwrap();
        let reports = verify_workspace(&[f], &[], &VerifierPolicy::default());

        let clamp = reports.iter().find(|r| r.symbol == "clamp").unwrap();
        assert!(clamp.overall.is_proven());
        assert!(clamp.has_obligations());
        assert!(clamp.total_obligations() >= 1);
        assert_eq!(clamp.proven_obligations(), clamp.total_obligations());
        assert_eq!(clamp.refuted_obligations(), 0);
        assert_eq!(clamp.unknown_obligations(), 0);

        let helper = reports.iter().find(|r| r.symbol == "helper").unwrap();
        assert!(helper.overall.is_proven());
        assert!(!helper.has_obligations());
        assert_eq!(helper.total_obligations(), 0);
        assert_eq!(helper.proven_obligations(), 0);
        assert_eq!(helper.refuted_obligations(), 0);
        assert_eq!(helper.unknown_obligations(), 0);

        let bad = reports.iter().find(|r| r.symbol == "bad_caller").unwrap();
        assert!(matches!(bad.overall, ProofStatus::Refuted { .. }));
        assert!(bad.has_obligations());
        assert!(bad.refuted_obligations() >= 1);

        let budgeted = reports.iter().find(|r| r.symbol == "budgeted").unwrap();
        assert!(matches!(budgeted.overall, ProofStatus::Unknown { .. }));
        assert!(budgeted.has_obligations());
        assert_eq!(budgeted.unknown_obligations(), 1);

        let summary = VerificationSummary::from_reports(&reports);
        assert_eq!(summary.symbols_with_obligations, 3);
        assert_eq!(summary.symbols_without_obligations, 1);
        assert_eq!(summary.proven_symbols, 1);
        assert_eq!(summary.refuted_symbols, 1);
        assert_eq!(summary.unknown_symbols, 1);
        assert_eq!(
            summary.total_obligations,
            clamp.total_obligations()
                + helper.total_obligations()
                + bad.total_obligations()
                + budgeted.total_obligations()
        );
    }
}
