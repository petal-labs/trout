//! `trout publish`: stage a package, run the publish gates on the extracted archive, and
//! build the unsigned release record. Publishing itself happens in CI; locally only
//! `--dry-run` is available, plus `--init-workflow` to write the CI workflow and
//! `--yank` / `--unyank` to edit the owner's yank requests.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use trout_check::checker::TrustAuditEntry;
use trout_check::lock::VerifierPolicy;
use trout_check::manifest::{DependencySource, TroutManifest};
use trout_check::pkg::compute_package_spec_closure;
use trout_check::pkg::source::compute_tree_merkle_hash;
use trout_check::{CheckOptions, ResolveOptions};
use trout_kernel::JsonVal;
use trout_lsp::json_rpc::{json_obj_get, json_str, parse_json};
use trout_registry::archive::{ArchiveLimits, extract_tar};
use trout_registry::model::ProofCounts;
use trout_registry::publish::{DerivedSummary, PUBLIC_REGISTRY_ID, Staged, build_record, stage};
use trout_syntax::{
    ast::{ImplMemberKind, SourceFile, TopItemKind},
    parse_source,
};
use trout_verify::smt::discover_cvc5;

use trout_registry::intake::{
    DEFAULT_WORKFLOW, GITHUB_ISSUER, YANKS_PATH, YankFile, workflow_identity,
};

/// The commit this binary was built from, or `unknown`.
const BUILD_COMMIT: &str = env!("TROUT_BUILD_COMMIT");

/// Which publish gates to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gates {
    /// `fmt`, `check` and `verify`, plus the derived summary. Runs no package code.
    Static,
    /// `trout test` only. Runs package code.
    Test,
    /// Every gate.
    All,
}

/// Gate results. `None` means the gate was not run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateReport {
    pub fmt: Option<bool>,
    pub check: Option<bool>,
    pub verify: Option<bool>,
    pub test: Option<bool>,
    /// Values derived from the extracted archive; present only when the static gates pass.
    pub summary: Option<DerivedSummary>,
    /// Commands run and their output. Each gate failure is a line starting with
    /// [`GATE_ERROR`].
    pub log: String,
}

/// Prefix of the log lines that explain a gate failure.
pub const GATE_ERROR: &str = "gate error: ";

impl GateReport {
    /// The gate failures recorded in the log, in order.
    pub fn errors(&self) -> Vec<String> {
        self.log
            .lines()
            .filter_map(|l| l.strip_prefix(GATE_ERROR))
            .map(str::to_string)
            .collect()
    }

    /// Whether every gate that `which` asks for ran and passed.
    pub fn passed(&self, which: Gates) -> bool {
        let wanted: &[Option<bool>] = match which {
            Gates::Static => &[self.fmt, self.check, self.verify],
            Gates::Test => &[self.test],
            Gates::All => &[self.fmt, self.check, self.verify, self.test],
        };
        wanted.iter().all(|g| *g == Some(true)) && (which == Gates::Test || self.summary.is_some())
    }
}

/// `trout <version>+<commit>`, the toolchain named in release records.
pub fn toolchain_string() -> String {
    format!("trout {}+{BUILD_COMMIT}", env!("CARGO_PKG_VERSION"))
}

/// Refuses a toolchain string whose commit is unknown: such a build cannot be pinned.
fn check_toolchain(toolchain: &str) -> Result<(), String> {
    match toolchain.rsplit_once('+') {
        Some((_, commit)) if commit != "unknown" && !commit.is_empty() => Ok(()),
        _ => Err(format!(
            "toolchain `{toolchain}` has an unknown commit; build trout from a git checkout to publish"
        )),
    }
}

/// Extracts `1.3.2` from `This is cvc5 version 1.3.2 [git tag ...]`.
fn parse_cvc5_version(output: &str) -> Option<String> {
    let line = output.lines().next()?;
    let mut words = line.split_whitespace();
    words.find(|w| *w == "version")?;
    let version = words.next()?;
    version
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        .then(|| version.to_string())
}

/// The version of the cvc5 the verifier itself would use, from `cvc5 --version`.
fn cvc5_version() -> Result<String, String> {
    let Some(cvc5) = discover_cvc5() else {
        return Err(
            "cvc5 not found (TROUT_CVC5, ~/.trout/bin, PATH); run `trout setup cvc5`".to_string(),
        );
    };
    let out = Command::new(&cvc5)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run `{} --version`: {e}", cvc5.display()))?;
    if !out.status.success() {
        return Err(format!(
            "`{} --version` failed with {}",
            cvc5.display(),
            out.status
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    parse_cvc5_version(&text).ok_or_else(|| {
        format!(
            "cannot read the cvc5 version from `{}`",
            text.lines().next().unwrap_or("").trim()
        )
    })
}

/// `cvc5 <version>;<policy>`, the verifier profile named in release records. Runs
/// `cvc5 --version` on the binary the verifier itself would use.
pub fn verifier_profile(policy: &VerifierPolicy) -> Result<String, String> {
    let version = cvc5_version()?;
    Ok(format!("cvc5 {version};{}", policy.canonical_str()))
}

/// Checks that this build can name the pinned toolchain values a release record carries:
/// a known build commit and a cvc5 whose version can be read. Admission treats a failure
/// as "could not decide", since it is not the release's fault.
pub fn check_pin_available() -> Result<(), String> {
    check_toolchain(&toolchain_string())?;
    cvc5_version().map(|_| ())
}

/// Every `.tr` file under `dir`, relative and sorted.
fn tr_files(dir: &Path, rel: &str, out: &mut Vec<String>) -> Result<(), String> {
    let listing = fs::read_dir(dir).map_err(|e| format!("cannot read `{}`: {e}", dir.display()))?;
    let mut names = Vec::new();
    for entry in listing {
        let entry = entry.map_err(|e| format!("cannot read `{}`: {e}", dir.display()))?;
        names.push(entry.path());
    }
    names.sort();
    for path in names {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return Err(format!("`{}` is not a UTF-8 file name", path.display()));
        };
        let child = if rel.is_empty() {
            name.to_string()
        } else {
            format!("{rel}/{name}")
        };
        if path.is_dir() {
            tr_files(&path, &child, out)?;
        } else if name.ends_with(".tr") {
            out.push(child);
        }
    }
    Ok(())
}

struct Run {
    ok: bool,
    stdout: String,
}

/// Runs this trout binary with `args` in `dir`, appending the command and its output to `log`.
fn run_trout(exe: &Path, dir: &Path, args: &[&str], log: &mut String) -> Run {
    log.push_str(&format!("$ trout {}\n", args.join(" ")));
    match Command::new(exe)
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
    {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
            log.push_str(&stdout);
            log.push_str(&String::from_utf8_lossy(&out.stderr));
            log.push_str(&format!("[{}]\n", out.status));
            Run {
                ok: out.status.success(),
                stdout,
            }
        }
        Err(e) => {
            log.push_str(&format!("cannot run `{}`: {e}\n", exe.display()));
            Run {
                ok: false,
                stdout: String::new(),
            }
        }
    }
}

/// Proof counts from `trout verify --json` plus the trusted exemptions from the trust
/// audit. Exemptions are counted as obligations but never as proved, so
/// `proved + trusted_exemptions <= obligations`.
fn proof_counts(verify_json: &str, trusted_exemptions: u64) -> Result<ProofCounts, String> {
    let doc = parse_json(verify_json).map_err(|e| format!("verify output is not JSON: {e}"))?;
    let Some(JsonVal::Array(reports)) = json_obj_get(&doc, "reports") else {
        return Err("verify output has no `reports`".to_string());
    };
    let mut counts = ProofCounts {
        obligations: trusted_exemptions,
        proved: 0,
        trusted_exemptions,
    };
    for report in reports {
        let Some(JsonVal::Array(obligations)) = json_obj_get(report, "obligations") else {
            return Err("verify report has no `obligations`".to_string());
        };
        for ob in obligations {
            counts.obligations += 1;
            if json_obj_get(ob, "status").and_then(json_str) == Some("proven") {
                counts.proved += 1;
            }
        }
    }
    Ok(counts)
}

fn is_test_fn(attrs: &[trout_syntax::ast::Attr]) -> bool {
    attrs
        .iter()
        .any(|a| a.name == "test" || a.name == "sim_test")
}

/// Whether `file` is one of `own`'s modules: not the standard library, not a dependency.
fn is_own_module(file: &SourceFile, own: &str) -> bool {
    file.std_module.is_none() && file.package_id.as_deref().is_none_or(|p| p == own)
}

/// The effects the package declares: the union of the declared effects of every non-test
/// function, impl method and trusted extern function in `own`'s loaded modules (`files` is
/// what the checker loaded, so unreachable shipped files do not count). Each declaration
/// is read on its own, so functions sharing a name cannot hide each other. `@test` and
/// `@sim_test` functions ship as source but are not part of what consumers call; standard
/// library and dependency modules are not this package's code. Only ambient effects are
/// kept: `Alloc(pool)` and effect variables of polymorphic signatures are not capabilities
/// a consumer grants, and the registry rejects any other name in `effects`.
fn own_effects(files: &[SourceFile], own: &str) -> Vec<String> {
    let mut names = BTreeSet::new();
    for file in files.iter().filter(|f| is_own_module(f, own)) {
        for item in &file.items {
            match &item.kind {
                TopItemKind::Fn(f) if !is_test_fn(&item.attrs) => {
                    names.extend(f.sig.effects.iter().map(|e| e.name.clone()));
                }
                TopItemKind::Impl(imp) => {
                    for m in &imp.members {
                        if let ImplMemberKind::Fn(f) = &m.kind {
                            names.extend(f.sig.effects.iter().map(|e| e.name.clone()));
                        }
                    }
                }
                TopItemKind::ExternBlock(ex) => {
                    for sig in &ex.fns {
                        names.extend(sig.effects.iter().map(|e| e.name.clone()));
                    }
                }
                _ => {}
            }
        }
    }
    names
        .into_iter()
        .filter(|n| TroutManifest::is_ambient_effect(n))
        .collect()
}

/// Refuses test-function names that could hide a shipped function: a test name declared by
/// any other top-level function in the shipped sources, or declared by two tests.
fn check_test_names(sources: &[(String, SourceFile)]) -> Result<(), String> {
    let mut declared: BTreeMap<&str, Vec<(&str, bool)>> = BTreeMap::new();
    for (rel, file) in sources {
        for item in &file.items {
            if let TopItemKind::Fn(f) = &item.kind {
                declared
                    .entry(f.sig.name.as_str())
                    .or_default()
                    .push((rel.as_str(), is_test_fn(&item.attrs)));
            }
        }
    }
    let mut problems = Vec::new();
    for (name, decls) in &declared {
        if decls.len() > 1 && decls.iter().any(|(_, test)| *test) {
            let mut places: Vec<String> = decls
                .iter()
                .map(|(rel, test)| format!("{rel}{}", if *test { " (@test)" } else { "" }))
                .collect();
            places.sort();
            problems.push(format!("`{name}` in {}", places.join(", ")));
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "a test function shares its name with another function, so its effects cannot be told apart; rename it: {}",
            problems.join("; ")
        ))
    }
}

/// Every shipped `.tr` file of the extracted package, parsed, keyed by relative path.
fn parse_shipped(extracted: &Path) -> Result<Vec<(String, SourceFile)>, String> {
    let mut files = Vec::new();
    tr_files(extracted, "", &mut files)?;
    files
        .into_iter()
        .map(|rel| {
            let src = fs::read_to_string(extracted.join(&rel))
                .map_err(|e| format!("cannot read `{rel}`: {e}"))?;
            let ast = parse_source(&src)
                .map_err(|e| format!("parse error in `{rel}` ({}): {}", e.code, e.message))?;
            Ok((rel, ast))
        })
        .collect()
}

/// What the trust audit says a release trusts rather than proves.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TrustSummary {
    /// `[ffi.<name>]` table names and trusted extern symbols.
    ffi: Vec<String>,
    /// Qualified names of `@unverified` functions.
    unverified: Vec<String>,
    /// `@unverified` functions plus trusted extern functions: contracts assumed, not proved.
    trusted_exemptions: u64,
}

/// Summarises the checker's trust audit for `own`'s code. Entries about dependencies are
/// left out: the record describes this package only. An entry of a kind this toolchain does
/// not know is an error, so the record cannot understate what is trusted.
fn trust_summary(entries: &[TrustAuditEntry], own: &str) -> Result<TrustSummary, String> {
    let mut ffi = BTreeSet::new();
    let mut trusted_externs = BTreeSet::new();
    let mut unverified = BTreeSet::new();
    for entry in entries {
        let symbol = entry.symbol.as_str();
        let known = matches!(
            entry.kind.as_str(),
            "ffi_lib" | "trusted_ffi" | "unverified" | "transitively_tainted"
        );
        if !known {
            return Err(format!(
                "trust audit has an entry of unknown kind `{}` (`{symbol}`)",
                entry.kind
            ));
        }
        // The checker marks entries about dependency code with their package.
        if entry.package.as_deref().is_some_and(|p| p != own) {
            continue;
        }
        match entry.kind.as_str() {
            "ffi_lib" => {
                let name = symbol.rsplit_once("::ffi::").map_or(symbol, |(_, n)| n);
                ffi.insert(name.to_string());
            }
            "trusted_ffi" => {
                ffi.insert(symbol.to_string());
                trusted_externs.insert(symbol.to_string());
            }
            "unverified" => {
                unverified.insert(symbol.to_string());
            }
            // A verified caller of an `@unverified` function: the callee is already listed.
            _ => {}
        }
    }
    Ok(TrustSummary {
        trusted_exemptions: (trusted_externs.len() + unverified.len()) as u64,
        ffi: ffi.into_iter().collect(),
        unverified: unverified.into_iter().collect(),
    })
}

/// Names of dependencies that need the registry resolver (#33), from the extracted manifest.
fn registry_dependencies(manifest: &TroutManifest) -> Vec<String> {
    manifest
        .dependencies
        .values()
        .chain(manifest.dev_dependencies.values())
        .filter(|d| matches!(d.source, DependencySource::Registry { .. }))
        .map(|d| d.alias.clone())
        .collect()
}

/// Runs the publish gates on an extracted archive. Gates spawn this trout binary inside
/// `extracted` and never look at a working copy. The derived summary is computed only when
/// `fmt`, `check` and `verify` all pass.
pub fn run_gates(extracted: &Path, which: Gates) -> GateReport {
    let mut report = GateReport {
        fmt: None,
        check: None,
        verify: None,
        test: None,
        summary: None,
        log: String::new(),
    };
    let fail = |report: &mut GateReport, message: String| {
        report.log.push_str(&format!("{GATE_ERROR}{message}\n"));
    };
    let wants_static = matches!(which, Gates::Static | Gates::All);
    let wants_test = matches!(which, Gates::Test | Gates::All);

    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            fail(&mut report, format!("cannot locate the trout binary: {e}"));
            if wants_static {
                report.fmt = Some(false);
                report.check = Some(false);
                report.verify = Some(false);
            }
            if wants_test {
                report.test = Some(false);
            }
            return report;
        }
    };
    let manifest_path = extracted.join("trout.toml");
    let manifest = match fs::read_to_string(&manifest_path)
        .map_err(|e| e.to_string())
        .and_then(|src| TroutManifest::parse_toml(&src).map_err(|e| format!("{e}")))
    {
        Ok(m) => m,
        Err(e) => {
            fail(
                &mut report,
                format!("cannot read the archived `trout.toml`: {e}"),
            );
            if wants_static {
                report.check = Some(false);
            }
            return report;
        }
    };
    let needs_registry = registry_dependencies(&manifest);
    let resolvable = needs_registry.is_empty();

    let mut verify_stdout = String::new();
    if wants_static {
        let mut files = Vec::new();
        report.fmt = Some(match tr_files(extracted, "", &mut files) {
            Ok(()) if files.is_empty() => true,
            Ok(()) => {
                let mut args = vec!["fmt", "--check"];
                args.extend(files.iter().map(String::as_str));
                let run = run_trout(&exe, extracted, &args, &mut report.log);
                if !run.ok {
                    fail(
                        &mut report,
                        "fmt: sources are not formatted (`trout fmt`)".into(),
                    );
                }
                run.ok
            }
            Err(e) => {
                fail(&mut report, format!("fmt: {e}"));
                false
            }
        });

        if resolvable {
            let run = run_trout(
                &exe,
                extracted,
                &[
                    "check",
                    "--strict",
                    "--json",
                    "--offline",
                    "--manifest",
                    "trout.toml",
                ],
                &mut report.log,
            );
            if !run.ok {
                fail(&mut report, "check: `trout check --strict` failed".into());
            }
            report.check = Some(run.ok);

            let run = run_trout(
                &exe,
                extracted,
                &[
                    "verify",
                    "--strict",
                    "--json",
                    "--offline",
                    "--manifest",
                    "trout.toml",
                ],
                &mut report.log,
            );
            if !run.ok {
                fail(&mut report, "verify: `trout verify --strict` failed".into());
            }
            verify_stdout = run.stdout;
            report.verify = Some(run.ok);
        } else {
            fail(
                &mut report,
                format!(
                    "check: dependency {} requires registry resolution (#33)",
                    needs_registry
                        .iter()
                        .map(|n| format!("`{n}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            );
            report.check = Some(false);
        }

        // The toolchain and verifier profile pin what verified the package: a build that
        // cannot name them fails the verify gate.
        let policy = manifest.verifier_policy();
        let toolchain = toolchain_string();
        let pinned = check_toolchain(&toolchain).and_then(|()| verifier_profile(&policy));
        let profile = match pinned {
            Ok(profile) => Some(profile),
            Err(e) => {
                fail(&mut report, format!("verify: {e}"));
                report.verify = Some(false);
                None
            }
        };

        if let (Some(profile), Some(true), Some(true), Some(true)) =
            (profile, report.fmt, report.check, report.verify)
        {
            match derive_summary(
                extracted,
                &manifest.package_name,
                &policy,
                &verify_stdout,
                &mut report.log,
            ) {
                Ok(mut summary) => {
                    summary.toolchain = toolchain;
                    summary.verifier_profile = profile;
                    report.summary = Some(summary);
                }
                Err(e) => {
                    fail(&mut report, format!("verify: {e}"));
                    report.verify = Some(false);
                }
            }
        }
    }

    if wants_test {
        if resolvable {
            let run = run_trout(
                &exe,
                extracted,
                &["test", "--offline", "--manifest", "trout.toml"],
                &mut report.log,
            );
            if !run.ok {
                fail(&mut report, "test: `trout test` failed".into());
            }
            report.test = Some(run.ok);
        } else if which == Gates::Test {
            fail(
                &mut report,
                "test: dependencies require registry resolution (#33)".into(),
            );
            report.test = Some(false);
        }
    }
    report
}

/// Hashes, effects, trust lists and proof counts of the extracted package. Effects and
/// the trust audit come from the same loader and checker as `trout query effects` and
/// `trout query trust-audit`, so test functions are taken from exactly the modules those
/// queries see. The toolchain and verifier profile are filled in by the caller.
fn derive_summary(
    extracted: &Path,
    own: &str,
    policy: &VerifierPolicy,
    verify_stdout: &str,
    log: &mut String,
) -> Result<DerivedSummary, String> {
    let source_tree_hash = compute_tree_merkle_hash(extracted)
        .map_err(|e| format!("source tree hash: error[{}]: {}", e.code, e.message))?;
    let spec_closure_hash = compute_package_spec_closure(extracted, policy)
        .map_err(|e| format!("spec closure hash: error[{}]: {}", e.code, e.message))?;
    let manifest = extracted.join("trout.toml");
    log.push_str("$ (in process) load and check trout.toml for effects and trust audit\n");
    let db = crate::load_db_with_options(
        &[manifest.to_string_lossy().into_owned()],
        &ResolveOptions {
            offline: true,
            ..ResolveOptions::default()
        },
    )
    .map_err(|e| format!("cannot load the package for the summary: {e}"))?;
    let checked = db.check(CheckOptions {
        strict_verify: false,
    });
    check_test_names(&parse_shipped(extracted)?)?;
    let trust = trust_summary(&checked.trust_audit, own)?;
    Ok(DerivedSummary {
        source_tree_hash,
        spec_closure_hash,
        effects: own_effects(&db.files(), own),
        proof_counts: proof_counts(verify_stdout, trust.trusted_exemptions)?,
        ffi: trust.ffi,
        unverified: trust.unverified,
        toolchain: String::new(),
        verifier_profile: String::new(),
    })
}

/// A fresh, empty directory under the system temp dir, removed on drop.
pub(crate) struct TempDir(pub(crate) PathBuf);

impl TempDir {
    pub(crate) fn new() -> Result<Self, String> {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let path =
            std::env::temp_dir().join(format!("trout-publish-{}-{nanos}-{n}", std::process::id()));
        fs::create_dir(&path).map_err(|e| format!("cannot create `{}`: {e}", path.display()))?;
        Ok(Self(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Options {
    dry_run: bool,
    stage_only: bool,
    init_workflow: bool,
    yank: Option<String>,
    unyank: Option<String>,
    reason: Option<String>,
    json: bool,
    out: Option<PathBuf>,
    manifest: PathBuf,
    package: Option<String>,
}

/// What `trout publish` was asked to do.
enum Mode {
    /// No mode flag: explain that publishing happens in CI.
    Explain,
    DryRun,
    /// Stage the archive only: no gates, no package code.
    StageOnly {
        out: PathBuf,
    },
    InitWorkflow,
    Yank {
        version: String,
        reason: String,
    },
    Unyank {
        version: String,
    },
}

impl Options {
    fn mode(&self) -> Result<Mode, String> {
        let chosen = [
            self.dry_run,
            self.stage_only,
            self.init_workflow,
            self.yank.is_some(),
            self.unyank.is_some(),
        ]
        .iter()
        .filter(|m| **m)
        .count();
        if chosen > 1 {
            return Err(
                "choose one of `--dry-run`, `--stage-only`, `--init-workflow`, `--yank` and \
                 `--unyank`"
                    .into(),
            );
        }
        if self.reason.is_some() && self.yank.is_none() {
            return Err("`--reason` is only used with `--yank`".into());
        }
        if (self.json || self.out.is_some()) && chosen == 1 && !self.dry_run && !self.stage_only {
            return Err(
                "`--json` and `--out` are only used with `--dry-run` and `--stage-only`".into(),
            );
        }
        if self.init_workflow && self.package.is_some() {
            return Err(
                "`--init-workflow` writes the workflow for a single-package repository; run it \
                 in the package directory without `-p`"
                    .into(),
            );
        }
        Ok(if self.dry_run {
            Mode::DryRun
        } else if self.stage_only {
            let Some(out) = &self.out else {
                return Err("`--stage-only` requires `--out DIR`".into());
            };
            Mode::StageOnly { out: out.clone() }
        } else if self.init_workflow {
            Mode::InitWorkflow
        } else if let Some(version) = &self.yank {
            let Some(reason) = &self.reason else {
                return Err("`--yank` requires `--reason TEXT`".into());
            };
            Mode::Yank {
                version: version.clone(),
                reason: reason.clone(),
            }
        } else if let Some(version) = &self.unyank {
            Mode::Unyank {
                version: version.clone(),
            }
        } else {
            Mode::Explain
        })
    }
}

fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut opts = Options {
        dry_run: false,
        stage_only: false,
        init_workflow: false,
        yank: None,
        unyank: None,
        reason: None,
        json: false,
        out: None,
        manifest: PathBuf::from("trout.toml"),
        package: None,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dry-run" => opts.dry_run = true,
            "--stage-only" => opts.stage_only = true,
            "--init-workflow" => opts.init_workflow = true,
            "--yank" => {
                i += 1;
                let v = args.get(i).ok_or("`--yank` requires a VERSION")?;
                opts.yank = Some(v.clone());
            }
            "--unyank" => {
                i += 1;
                let v = args.get(i).ok_or("`--unyank` requires a VERSION")?;
                opts.unyank = Some(v.clone());
            }
            "--reason" => {
                i += 1;
                let r = args.get(i).ok_or("`--reason` requires TEXT")?;
                opts.reason = Some(r.clone());
            }
            "--json" => opts.json = true,
            "--out" => {
                i += 1;
                let dir = args.get(i).ok_or("`--out` requires a directory")?;
                opts.out = Some(PathBuf::from(dir));
            }
            "--manifest" => {
                i += 1;
                let path = args
                    .get(i)
                    .ok_or("`--manifest` requires a path to `trout.toml`")?;
                opts.manifest = PathBuf::from(path);
            }
            "-p" | "--package" => {
                i += 1;
                let name = args
                    .get(i)
                    .ok_or("`--package` requires a workspace member name")?;
                opts.package = Some(name.clone());
            }
            other => return Err(format!("unexpected argument `{other}` for `trout publish`")),
        }
        i += 1;
    }
    Ok(opts)
}

fn read_manifest(path: &Path) -> Result<TroutManifest, String> {
    let src =
        fs::read_to_string(path).map_err(|e| format!("cannot read `{}`: {e}", path.display()))?;
    TroutManifest::parse_toml(&src).map_err(|e| {
        format!(
            "`{}` is invalid: error[{}]: {}",
            path.display(),
            e.code,
            e.message
        )
    })
}

/// The directory of the package to publish: the manifest's own, or with `-p` the workspace
/// member of that name.
fn package_dir(opts: &Options) -> Result<PathBuf, String> {
    let manifest_path = if opts.manifest.is_dir() {
        opts.manifest.join("trout.toml")
    } else {
        opts.manifest.clone()
    };
    let dir = manifest_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .to_path_buf();
    let manifest = read_manifest(&manifest_path)?;
    let Some(want) = &opts.package else {
        if !manifest.has_package {
            return Err(format!(
                "`{}` is a workspace root; choose a member with `-p PKG`",
                manifest_path.display()
            ));
        }
        return Ok(dir);
    };
    if manifest.has_package && manifest.package_name == *want {
        return Ok(dir);
    }
    for member in manifest.workspace.iter().flat_map(|ws| &ws.members) {
        let member_dir = dir.join(member);
        let m = read_manifest(&member_dir.join("trout.toml"))?;
        if m.package_name == *want {
            return Ok(member_dir);
        }
    }
    Err(format!(
        "no workspace member named `{want}` in `{}`",
        manifest_path.display()
    ))
}

fn human_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if b < KB * KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{:.1} MB", b / (KB * KB))
    }
}

fn str_array(items: &[String]) -> JsonVal {
    JsonVal::Array(items.iter().cloned().map(JsonVal::Str).collect())
}

fn opt_bool(v: Option<bool>) -> JsonVal {
    v.map_or(JsonVal::Null, JsonVal::Bool)
}

struct Outcome {
    staged: Staged,
    skipped: Vec<String>,
    gates: GateReport,
    record_bytes: Option<Vec<u8>>,
    errors: Vec<String>,
}

impl Outcome {
    fn ok(&self) -> bool {
        self.errors.is_empty() && self.record_bytes.is_some()
    }

    fn tar_name(&self) -> String {
        format!("{}-{}.tar", self.staged.name, self.staged.version)
    }

    fn to_json(&self) -> Result<JsonVal, String> {
        let s = &self.staged;
        let summary = self.gates.summary.as_ref();
        let mut o = BTreeMap::new();
        o.insert("package".into(), JsonVal::Str(s.name.clone()));
        o.insert("version".into(), JsonVal::Str(s.version.clone()));
        o.insert("registry".into(), JsonVal::Str(PUBLIC_REGISTRY_ID.into()));
        o.insert("dry_run".into(), JsonVal::Bool(true));
        o.insert("ok".into(), JsonVal::Bool(self.ok()));
        o.insert("errors".into(), str_array(&self.errors));
        o.insert(
            "files".into(),
            JsonVal::Array(
                s.files
                    .iter()
                    .map(|f| {
                        let mut e = BTreeMap::new();
                        e.insert("path".into(), JsonVal::Str(f.path.clone()));
                        e.insert("size".into(), JsonVal::Int(f.contents.len() as i128));
                        JsonVal::Object(e)
                    })
                    .collect(),
            ),
        );
        o.insert("skipped".into(), str_array(&self.skipped));
        o.insert(
            "dependencies".into(),
            JsonVal::Array(
                s.dependencies
                    .iter()
                    .map(|d| {
                        let mut e = BTreeMap::new();
                        e.insert("name".into(), JsonVal::Str(d.name.clone()));
                        e.insert("registry_id".into(), JsonVal::Str(d.registry_id.clone()));
                        e.insert("req".into(), JsonVal::Str(d.req.clone()));
                        JsonVal::Object(e)
                    })
                    .collect(),
            ),
        );
        o.insert(
            "effects".into(),
            summary.map_or(JsonVal::Null, |d| str_array(&d.effects)),
        );
        o.insert(
            "ffi".into(),
            summary.map_or(JsonVal::Null, |d| str_array(&d.ffi)),
        );
        o.insert(
            "unverified".into(),
            summary.map_or(JsonVal::Null, |d| str_array(&d.unverified)),
        );
        o.insert(
            "proof_counts".into(),
            summary.map_or(JsonVal::Null, |d| {
                let c = &d.proof_counts;
                let mut e = BTreeMap::new();
                e.insert("obligations".into(), JsonVal::Int(c.obligations as i128));
                e.insert("proved".into(), JsonVal::Int(c.proved as i128));
                e.insert(
                    "trusted_exemptions".into(),
                    JsonVal::Int(c.trusted_exemptions as i128),
                );
                JsonVal::Object(e)
            }),
        );
        o.insert(
            "source_tree_hash".into(),
            summary.map_or(JsonVal::Null, |d| JsonVal::Str(d.source_tree_hash.clone())),
        );
        o.insert(
            "spec_closure_hash".into(),
            summary.map_or(JsonVal::Null, |d| JsonVal::Str(d.spec_closure_hash.clone())),
        );
        let mut archive = BTreeMap::new();
        archive.insert("file".into(), JsonVal::Str(self.tar_name()));
        archive.insert("sha256".into(), JsonVal::Str(s.archive_sha256.clone()));
        archive.insert("size".into(), JsonVal::Int(s.archive.len() as i128));
        o.insert("archive".into(), JsonVal::Object(archive));
        let g = &self.gates;
        let mut gates = BTreeMap::new();
        gates.insert("fmt".into(), opt_bool(g.fmt));
        gates.insert("check".into(), opt_bool(g.check));
        gates.insert("verify".into(), opt_bool(g.verify));
        gates.insert("test".into(), opt_bool(g.test));
        o.insert("gates".into(), JsonVal::Object(gates));
        let record = match &self.record_bytes {
            Some(bytes) => parse_json(&String::from_utf8_lossy(bytes))
                .map_err(|e| format!("release record is not JSON: {e}"))?,
            None => JsonVal::Null,
        };
        o.insert("record".into(), record);
        Ok(JsonVal::Object(o))
    }

    fn to_text(&self) -> String {
        let s = &self.staged;
        let summary = self.gates.summary.as_ref();
        let none = |items: &[String]| {
            if items.is_empty() {
                "none".to_string()
            } else {
                items.join(", ")
            }
        };
        let total: u64 = s.files.iter().map(|f| f.contents.len() as u64).sum();
        let files: Vec<String> = s.files.iter().map(|f| f.path.clone()).collect();
        let deps: Vec<String> = s
            .dependencies
            .iter()
            .map(|d| format!("{} {}", d.name, d.req))
            .collect();
        let mut out = String::new();
        out.push_str(&format!(
            "{} {} → {PUBLIC_REGISTRY_ID}\n",
            s.name, s.version
        ));
        out.push_str(&format!(
            "  files      {}   ({} files, {})\n",
            files.join(", "),
            files.len(),
            human_size(total)
        ));
        out.push_str(&format!("  skipped    {}\n", none(&self.skipped)));
        out.push_str(&format!("  deps       {}\n", none(&deps)));
        match summary {
            Some(d) => {
                let flag = |items: &[String]| {
                    if items.is_empty() {
                        "no".to_string()
                    } else {
                        format!("yes ({})", items.join(", "))
                    }
                };
                out.push_str(&format!(
                    "  effects    {:<16} ffi: {}   @unverified: {}\n",
                    none(&d.effects),
                    flag(&d.ffi),
                    flag(&d.unverified)
                ));
                let c = &d.proof_counts;
                out.push_str(&format!(
                    "  proofs     {}/{} obligations proved, {} trust exemptions\n",
                    c.proved, c.obligations, c.trusted_exemptions
                ));
            }
            None => {
                out.push_str("  effects    unavailable (gates failed)\n");
                out.push_str("  proofs     unavailable (gates failed)\n");
            }
        }
        let hex = &s.archive_sha256;
        let short = if hex.len() > 8 {
            format!("{}…{}", &hex[..4], &hex[hex.len() - 4..])
        } else {
            hex.clone()
        };
        out.push_str(&format!(
            "  archive    sha256:{short}  ({}, {})\n",
            self.tar_name(),
            human_size(s.archive.len() as u64)
        ));
        let mark = |g: Option<bool>| match g {
            Some(true) => "✓",
            Some(false) => "✗",
            None => "–",
        };
        let g = &self.gates;
        out.push_str(&format!(
            "  gates      fmt {}  check {}  verify {}  test {}\n",
            mark(g.fmt),
            mark(g.check),
            mark(g.verify),
            mark(g.test)
        ));
        for e in &self.errors {
            out.push_str(&format!("error: {e}\n"));
        }
        out.push_str("dry run: nothing was published\n");
        out
    }
}

/// Stages the package, runs every gate on the extracted archive and builds the record.
fn dry_run(pkg_dir: &Path) -> Result<Outcome, String> {
    let staged = stage(pkg_dir).map_err(|e| e.to_string())?;
    let skipped = staged
        .skipped
        .iter()
        .map(|name| {
            let meta = fs::symlink_metadata(pkg_dir.join(name));
            if meta.is_ok_and(|m| m.is_dir()) {
                format!("{name}/")
            } else {
                name.clone()
            }
        })
        .collect();
    let tmp = TempDir::new()?;
    let extracted = tmp.0.join("pkg");
    fs::create_dir(&extracted)
        .map_err(|e| format!("cannot create `{}`: {e}", extracted.display()))?;
    let root = format!("{}-{}", staged.name, staged.version);
    extract_tar(&staged.archive, &root, &ArchiveLimits::DEFAULT, &extracted)
        .map_err(|e| e.to_string())?;
    let gates = run_gates(&extracted, Gates::All);
    let mut errors = gates.errors();
    let record_bytes = if gates.passed(Gates::All) {
        gates
            .summary
            .as_ref()
            .map(|summary| build_record(&staged, summary).to_bytes())
    } else {
        None
    };
    if record_bytes.is_none() && errors.is_empty() {
        errors.push("gates did not all pass".to_string());
    }
    Ok(Outcome {
        staged,
        skipped,
        gates,
        record_bytes,
        errors,
    })
}

fn write_out(dir: &Path, outcome: &Outcome, report: &str) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("cannot create `{}`: {e}", dir.display()))?;
    let write = |name: &str, bytes: &[u8]| {
        let path = dir.join(name);
        fs::write(&path, bytes).map_err(|e| format!("cannot write `{}`: {e}", path.display()))
    };
    let s = &outcome.staged;
    write(&outcome.tar_name(), &s.archive)?;
    let record_name = format!("{}-{}.record.json", s.name, s.version);
    match &outcome.record_bytes {
        Some(bytes) => write(&record_name, bytes)?,
        None => {
            // Never leave a record from an earlier run next to a failing report.
            let stale = dir.join(&record_name);
            if stale.is_file() {
                fs::remove_file(&stale)
                    .map_err(|e| format!("cannot remove `{}`: {e}", stale.display()))?;
            }
        }
    }
    write("report.json", report.as_bytes())
}

/// The package workflow `--init-workflow` writes.
pub const WORKFLOW_TEMPLATE: &str = include_str!("../templates/publish.yml");

/// `OWNER/REPO` from a GitHub remote URL: `https://github.com/O/R(.git)`,
/// `git@github.com:O/R(.git)` or `ssh://git@github.com/O/R(.git)`.
pub fn parse_github_remote(url: &str) -> Option<String> {
    let url = url.trim();
    let path = if let Some(rest) = url.strip_prefix("git@github.com:") {
        rest
    } else {
        let rest = url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("ssh://"))?;
        let (authority, path) = rest.split_once('/')?;
        let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        let host = host.strip_suffix(":22").unwrap_or(host);
        if !host.eq_ignore_ascii_case("github.com") {
            return None;
        }
        path
    };
    let path = path.strip_suffix('/').unwrap_or(path);
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, repo) = path.split_once('/')?;
    let owner_ok = !owner.is_empty()
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-');
    let repo_ok = !repo.is_empty()
        && repo != "."
        && repo != ".."
        && repo
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    (owner_ok && repo_ok).then(|| format!("{owner}/{repo}"))
}

/// `OWNER/REPO` of the `origin` remote of the repository containing `dir`.
fn origin_repo(dir: &Path) -> Result<String, String> {
    let out = Command::new("git")
        .args(["remote", "get-url", "origin"])
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run `git remote get-url origin`: {e}"))?;
    // Neither the URL nor git's message is printed: a remote URL can carry credentials.
    if !out.status.success() {
        return Err("`git remote get-url origin` found no origin remote".into());
    }
    let url = String::from_utf8_lossy(&out.stdout).trim().to_string();
    parse_github_remote(&url)
        .ok_or_else(|| "`git remote get-url origin` does not name a GitHub repository".to_string())
}

/// The top-level directory of the git work tree containing `dir`, or `None` when git is not
/// installed or `dir` is not inside a work tree.
fn git_toplevel(dir: &Path) -> Option<PathBuf> {
    let out = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(dir)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    let top = text.strip_suffix('\n').unwrap_or(&text);
    (!top.is_empty()).then(|| PathBuf::from(top))
}

/// Refuses a package that is not at the root of its git repository (a subdirectory or a
/// workspace member). The registered owner identity names `.github/workflows/<file>` at the
/// repository root, and intake reads `.trout/yanks.toml` there, so both commands only work
/// for a package at the root. When git or the repository is unavailable this is not checked.
fn require_repo_root(pkg_dir: &Path, command: &str) -> Result<(), String> {
    let Some(top) = git_toplevel(pkg_dir) else {
        return Ok(());
    };
    let resolve = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let (pkg, top) = (resolve(pkg_dir), resolve(&top));
    if pkg == top {
        return Ok(());
    }
    Err(format!(
        "`trout publish {command}` needs the package at the repository root, but the package \
         is in `{}` and the repository root is `{}`; publishing supports one package per \
         repository, at its root (not a subdirectory or a workspace member)",
        pkg.display(),
        top.display()
    ))
}

/// `path` relative to the package directory as the user would type it.
fn shown(pkg_dir: &Path, rel: &str) -> String {
    if pkg_dir == Path::new(".") {
        rel.to_string()
    } else {
        pkg_dir.join(rel).display().to_string()
    }
}

/// Writes the workflow template (never overwriting) and prints the owner identity.
fn init_workflow(pkg_dir: &Path) -> Result<(), String> {
    let manifest = read_manifest(&pkg_dir.join("trout.toml"))?;
    require_repo_root(pkg_dir, "--init-workflow")?;
    let path = pkg_dir.join(DEFAULT_WORKFLOW);
    let shown_path = shown(pkg_dir, DEFAULT_WORKFLOW);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("cannot create `{}`: {e}", dir.display()))?;
    }
    let mut file = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(format!(
                "`{shown_path}` already exists; remove it first to write a fresh template"
            ));
        }
        Err(e) => return Err(format!("cannot create `{shown_path}`: {e}")),
    };
    file.write_all(WORKFLOW_TEMPLATE.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("cannot write `{shown_path}`: {e}"))?;
    let repo = origin_repo(pkg_dir);
    let owner_repo = repo.as_deref().unwrap_or("<owner>/<repo>");
    println!("wrote {shown_path}");
    println!(
        "owner identity for {} (register it with trout-index):",
        manifest.package_name
    );
    println!(
        "  identity  {}",
        workflow_identity(owner_repo, DEFAULT_WORKFLOW)
    );
    println!("  issuer    {GITHUB_ISSUER}");
    println!(
        "the workflow path you register with trout-index must be this file's path, \
         {DEFAULT_WORKFLOW} (the registration form's default); if you rename the file, \
         register its new path"
    );
    if let Err(why) = &repo {
        eprintln!(
            "note: {why}; replace <owner>/<repo> with the GitHub repository that runs this workflow"
        );
    }
    println!(
        "next: commit the workflow, then push the tag v{} to publish",
        manifest.version
    );
    Ok(())
}

/// Stages the package and writes only `<name>-<version>.tar` to `out`. Runs no gates and
/// no package code, so the signing job can rebuild the archive from the tagged sources.
fn stage_only(pkg_dir: &Path, out: &Path, json: bool) -> Result<(), String> {
    let staged = stage(pkg_dir).map_err(|e| e.to_string())?;
    let file = format!("{}-{}.tar", staged.name, staged.version);
    fs::create_dir_all(out).map_err(|e| format!("cannot create `{}`: {e}", out.display()))?;
    let path = out.join(&file);
    fs::write(&path, &staged.archive)
        .map_err(|e| format!("cannot write `{}`: {e}", path.display()))?;
    if json {
        let mut archive = BTreeMap::new();
        archive.insert("file".into(), JsonVal::Str(file));
        archive.insert("sha256".into(), JsonVal::Str(staged.archive_sha256.clone()));
        archive.insert("size".into(), JsonVal::Int(staged.archive.len() as i128));
        let mut o = BTreeMap::new();
        o.insert("package".into(), JsonVal::Str(staged.name.clone()));
        o.insert("version".into(), JsonVal::Str(staged.version.clone()));
        o.insert("archive".into(), JsonVal::Object(archive));
        println!("{}", JsonVal::Object(o).to_pretty_string());
    } else {
        println!(
            "staged {} {} → {} ({})",
            staged.name,
            staged.version,
            path.display(),
            human_size(staged.archive.len() as u64)
        );
        println!("sha256:{}", staged.archive_sha256);
    }
    Ok(())
}

/// Applies `edit` to `.trout/yanks.toml` (an absent file is empty) and writes it back.
fn edit_yanks(
    pkg_dir: &Path,
    command: &str,
    edit: impl FnOnce(&mut YankFile) -> Result<(), String>,
) -> Result<(), String> {
    require_repo_root(pkg_dir, command)?;
    let path = pkg_dir.join(YANKS_PATH);
    let shown_path = shown(pkg_dir, YANKS_PATH);
    let mut file = match fs::read_to_string(&path) {
        Ok(src) => YankFile::parse(&src).map_err(|e| e.to_string())?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => YankFile::default(),
        Err(e) => return Err(format!("cannot read `{shown_path}`: {e}")),
    };
    edit(&mut file)?;
    let dir = path.parent().unwrap_or(pkg_dir);
    fs::create_dir_all(dir).map_err(|e| format!("cannot create `{}`: {e}", dir.display()))?;
    let tmp = dir.join(format!(".yanks.toml.tmp-{}", std::process::id()));
    fs::write(&tmp, file.to_toml())
        .map_err(|e| format!("cannot write `{}`: {e}", tmp.display()))?;
    fs::rename(&tmp, &path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("cannot write `{shown_path}`: {e}")
    })
}

fn print_yank_commit(pkg_dir: &Path, what: &str) {
    let shown_path = shown(pkg_dir, YANKS_PATH);
    println!("Commit and push it to the default branch; trout-index intake applies it:");
    println!("  git add {shown_path}");
    println!("  git commit -m \"{what}\"");
    println!("  git push");
}

fn yank(pkg_dir: &Path, version: &str, reason: &str) -> Result<(), String> {
    let name = read_manifest(&pkg_dir.join("trout.toml"))?.package_name;
    let mut replaced = false;
    edit_yanks(pkg_dir, "--yank", |file| {
        replaced = file.yank(version, reason).map_err(|e| e.to_string())?;
        Ok(())
    })?;
    let verb = if replaced {
        "updated the yank reason for"
    } else {
        "requested a yank of"
    };
    println!("{verb} {name} {version} in {}", shown(pkg_dir, YANKS_PATH));
    print_yank_commit(pkg_dir, &format!("Yank {name} {version}"));
    Ok(())
}

fn unyank(pkg_dir: &Path, version: &str) -> Result<(), String> {
    let name = read_manifest(&pkg_dir.join("trout.toml"))?.package_name;
    edit_yanks(pkg_dir, "--unyank", |file| {
        file.unyank(version).map_err(|e| e.to_string())
    })?;
    println!(
        "withdrew the yank request for {name} {version} in {}",
        shown(pkg_dir, YANKS_PATH)
    );
    print_yank_commit(pkg_dir, &format!("Unyank {name} {version}"));
    Ok(())
}

/// `trout publish --dry-run [--json] [--out DIR] [--manifest PATH] [-p PKG]`,
/// `trout publish --stage-only [--json] --out DIR [--manifest PATH] [-p PKG]`,
/// `trout publish --init-workflow [--manifest PATH]`,
/// `trout publish --yank VERSION --reason TEXT | --unyank VERSION [--manifest PATH] [-p PKG]`.
pub fn cmd_publish(args: &[String]) -> ExitCode {
    let parsed = parse_args(args).and_then(|o| o.mode().map(|m| (o, m)));
    let (opts, mode) = match parsed {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let side_command = match &mode {
        Mode::StageOnly { out } => {
            Some(package_dir(&opts).and_then(|d| stage_only(&d, out, opts.json)))
        }
        Mode::InitWorkflow => Some(package_dir(&opts).and_then(|d| init_workflow(&d))),
        Mode::Yank { version, reason } => {
            Some(package_dir(&opts).and_then(|d| yank(&d, version, reason)))
        }
        Mode::Unyank { version } => Some(package_dir(&opts).and_then(|d| unyank(&d, version))),
        Mode::Explain | Mode::DryRun => None,
    };
    if let Some(result) = side_command {
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::FAILURE
            }
        };
    }
    if matches!(mode, Mode::Explain) {
        let version = package_dir(&opts)
            .and_then(|dir| read_manifest(&dir.join("trout.toml")))
            .map_or_else(|_| "<version>".to_string(), |m| m.version);
        eprintln!(
            "Publishing happens in CI: push a tag v{version}. See trout publish --init-workflow."
        );
        return ExitCode::from(2);
    }
    let pkg_dir = match package_dir(&opts) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let outcome = match dry_run(&pkg_dir) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let report = match outcome.to_json() {
        Ok(j) => j.to_pretty_string(),
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(dir) = &opts.out
        && let Err(e) = write_out(dir, &outcome, &report)
    {
        eprintln!("error: {e}");
        return ExitCode::FAILURE;
    }
    if opts.json {
        println!("{report}");
    } else {
        print!("{}", outcome.to_text());
    }
    if !outcome.ok() && !opts.json {
        eprint!("{}", outcome.gates.log);
    }
    if outcome.ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cvc5_version_is_read_from_the_banner() {
        assert_eq!(
            parse_cvc5_version("This is cvc5 version 1.3.2 [git tag 1.3.2 branch HEAD]\n"),
            Some("1.3.2".to_string())
        );
        assert_eq!(parse_cvc5_version("cvc5 something else"), None);
        assert_eq!(parse_cvc5_version(""), None);
    }

    #[test]
    fn unknown_commit_is_refused() {
        assert!(check_toolchain("trout 0.2.0+unknown").is_err());
        assert!(check_toolchain("trout 0.2.0").is_err());
        assert!(check_toolchain("trout 0.2.0+0123abcd").is_ok());
        assert!(toolchain_string().starts_with(&format!("trout {}+", env!("CARGO_PKG_VERSION"))));
    }

    #[test]
    fn proof_counts_sum_obligations_and_exemptions() {
        let json = r#"{"reports":[{"obligations":[{"status":"proven"},{"status":"unknown"}]},{"obligations":[]},{"obligations":[{"status":"proven"}]}]}"#;
        assert_eq!(
            proof_counts(json, 0).unwrap(),
            ProofCounts {
                obligations: 3,
                proved: 2,
                trusted_exemptions: 0
            }
        );
        let counts = proof_counts(json, 2).unwrap();
        assert_eq!(
            counts,
            ProofCounts {
                obligations: 5,
                proved: 2,
                trusted_exemptions: 2
            }
        );
        assert!(counts.proved + counts.trusted_exemptions <= counts.obligations);
    }

    fn audit(symbol: &str, kind: &str, package: Option<&str>) -> TrustAuditEntry {
        TrustAuditEntry {
            symbol: symbol.to_string(),
            kind: kind.to_string(),
            detail: String::new(),
            package: package.map(str::to_string),
        }
    }

    fn module(src: &str, package: Option<&str>, std: bool) -> SourceFile {
        let mut f = parse_source(src).unwrap();
        f.package_id = package.map(str::to_string);
        if std {
            f.std_module = Some("std::x".into());
        }
        f
    }

    fn parsed(rel: &str, src: &str) -> (String, SourceFile) {
        (rel.to_string(), parse_source(src).unwrap())
    }

    #[test]
    fn own_effects_union_every_ambient_declaration() {
        let own = module(
            "struct A {}\n\nstruct B {}\n\nimpl A {\n    fn run() -> i64 ! Net {\n        1\n    }\n}\n\nimpl B {\n    fn run() -> i64 {\n        2\n    }\n}\n\nfn alloc(mut p: @stack) -> i64 ! Alloc(p) {\n    0\n}\n\nfn apply[!E](f: fn() -> i64 ! E) -> i64 ! E {\n    f()\n}\n\n@test\nfn t() ! IO {\n    assert(1 == 1)\n}\n",
            Some("app"),
            false,
        );
        let dep = module("fn d() -> i64 ! FS {\n    0\n}\n", Some("dep"), false);
        let std = module("fn s() -> i64 ! Mem {\n    0\n}\n", None, true);
        assert_eq!(own_effects(&[own, dep, std], "app"), vec!["Net"]);
    }

    #[test]
    fn test_name_collisions_are_refused() {
        let ok = [
            parsed("src/lib.tr", "fn add() -> i64 {\n    1\n}\n"),
            parsed("src/extra.tr", "@test\nfn t() {\n    assert(1 == 1)\n}\n"),
        ];
        assert!(check_test_names(&ok).is_ok());
        let clash = [
            parsed("src/lib.tr", "fn t() -> i64 {\n    1\n}\n"),
            parsed("src/extra.tr", "@test\nfn t() {\n    assert(1 == 1)\n}\n"),
        ];
        let err = check_test_names(&clash).unwrap_err();
        assert!(
            err.contains("`t` in src/extra.tr (@test), src/lib.tr"),
            "{err}"
        );
        let twice = [
            parsed("src/a.tr", "@test\nfn t() {\n    assert(1 == 1)\n}\n"),
            parsed("src/b.tr", "@test\nfn t() {\n    assert(1 == 1)\n}\n"),
        ];
        assert!(check_test_names(&twice).is_err());
    }

    #[test]
    fn trust_summary_lists_ffi_and_unverified_and_counts_exemptions() {
        let entries = [
            audit("app::ffi::zlib", "ffi_lib", None),
            audit("native_hook", "trusted_ffi", None),
            audit("raw", "unverified", None),
            audit("Counter::bump", "unverified", None),
            audit("caller", "transitively_tainted", None),
        ];
        assert_eq!(
            trust_summary(&entries, "app").unwrap(),
            TrustSummary {
                ffi: vec!["native_hook".to_string(), "zlib".to_string()],
                unverified: vec!["Counter::bump".to_string(), "raw".to_string()],
                trusted_exemptions: 3,
            }
        );
    }

    #[test]
    fn trust_summary_uses_entry_ownership_not_symbol_names() {
        let entries = [
            // Own entries whose names look like dependency symbols still count.
            audit("pkg__x__y", "trusted_ffi", None),
            audit("dep::raw", "unverified", None),
            // Entries the checker attributes to a dependency do not.
            audit("dep::ffi::zlib", "ffi_lib", Some("dep")),
            audit("dep::hook", "trusted_ffi", Some("dep")),
            audit("dep::other", "unverified", Some("dep")),
            audit("dep::caller", "transitively_tainted", Some("dep")),
        ];
        assert_eq!(
            trust_summary(&entries, "app").unwrap(),
            TrustSummary {
                ffi: vec!["pkg__x__y".to_string()],
                unverified: vec!["dep::raw".to_string()],
                trusted_exemptions: 2,
            }
        );
    }

    #[test]
    fn trust_summary_rejects_unknown_kinds() {
        let err = trust_summary(&[audit("x", "something_new", None)], "app").unwrap_err();
        assert!(err.contains("unknown kind `something_new`"), "{err}");
    }

    #[test]
    fn github_remotes_give_owner_and_repo() {
        for url in [
            "https://github.com/petal-labs/trout-http.git",
            "https://github.com/petal-labs/trout-http",
            "https://github.com/petal-labs/trout-http/",
            "https://token@github.com/petal-labs/trout-http.git",
            "git@github.com:petal-labs/trout-http.git",
            "git@github.com:petal-labs/trout-http",
            "ssh://git@github.com/petal-labs/trout-http.git",
            "ssh://git@github.com:22/petal-labs/trout-http.git\n",
        ] {
            assert_eq!(
                parse_github_remote(url).as_deref(),
                Some("petal-labs/trout-http"),
                "{url}"
            );
        }
        for url in [
            "https://gitlab.com/petal-labs/trout-http.git",
            "https://github.com.evil.example/petal-labs/trout-http",
            "https://github.com/petal-labs",
            "https://github.com/petal-labs/trout-http/tree/main",
            "https://github.com/petal_labs/trout-http",
            "git@github.com:petal-labs/..",
            "/srv/git/trout-http.git",
            "",
        ] {
            assert_eq!(parse_github_remote(url), None, "{url}");
        }
        assert_eq!(
            workflow_identity("petal-labs/trout-http", DEFAULT_WORKFLOW),
            "https://github.com/petal-labs/trout-http/.github/workflows/publish.yml@refs/tags/v*"
        );
    }

    /// Ruling W/X guards: every action is pinned to a full commit SHA with its version, the
    /// workflow grants nothing by default, and only `sign` may mint OIDC tokens.
    #[test]
    fn workflow_template_pins_actions_and_scopes_permissions() {
        let mut uses = 0;
        for line in WORKFLOW_TEMPLATE.lines() {
            let Some(spec) = line
                .trim_start()
                .trim_start_matches("- ")
                .strip_prefix("uses: ")
            else {
                continue;
            };
            uses += 1;
            let (action, rest) = spec.split_once('@').expect("pinned action");
            let (sha, comment) = rest.split_once(" # v").expect("version comment");
            assert!(!action.is_empty(), "{line}");
            assert!(
                sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()),
                "{line}"
            );
            assert!(
                comment.split('.').count() == 3
                    && comment.split('.').all(|p| p.parse::<u32>().is_ok()),
                "{line}"
            );
        }
        assert!(uses >= 8, "{uses}");
        assert!(WORKFLOW_TEMPLATE.contains("\npermissions: {}\n"));
        assert!(WORKFLOW_TEMPLATE.contains("tags: ['v*']"));
        assert_eq!(WORKFLOW_TEMPLATE.matches("id-token: write").count(), 1);
        let sign = WORKFLOW_TEMPLATE
            .split("\n  sign:\n")
            .nth(1)
            .expect("sign job");
        assert!(sign.contains("id-token: write"));
        assert!(
            !sign.contains("path: package\n") && !sign.contains("--dry-run"),
            "sign must not run the gates on package code"
        );
        assert!(
            !sign.contains("actions/cache"),
            "sign must build trout itself, never restore it from a cache"
        );
        assert!(
            sign.contains("--stage-only"),
            "sign must re-stage the archive"
        );
        assert!(WORKFLOW_TEMPLATE.contains("cosign-release: v3."));
        for line in WORKFLOW_TEMPLATE.lines() {
            if line.contains("${{") {
                assert!(
                    !line.trim_start().starts_with("run:")
                        && !line.contains("github.ref_name }}\"")
                        && !line.contains("github.event"),
                    "untrusted expression in a script: {line}"
                );
            }
        }
    }
}
