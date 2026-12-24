//! The grant review for `trout add` and `trout update` (Option B): before any registry
//! archive is fetched, the effects, FFI and `@unverified` functions the selected registry
//! packages' release records declare are compared with the root manifest's grants. A
//! missing grant refuses the command with a review and an exact `re-run with:` line; the
//! `--allow <pkg>:<Effect>`, `--trust-ffi <pkg>` and `--trust-unverified <pkg>` flags write
//! exactly the stated grants. Publisher-claimed proof counts are shown, never used.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

use trout_check::pkg::{
    WorkspacePlan, grant_capabilities_in_toml, grant_trust_in_toml, plan_workspace,
    upsert_dependency_in_toml,
};
use trout_check::{AMBIENT_EFFECTS, ResolveOptions};
use trout_kernel::JsonVal;

use crate::registry_accept::manifest_override;

/// The diagnostic code of a refusal for missing grants.
const CODE: &str = "E0179";

/// What a selected registry package's release record claims.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewedPackage {
    pub name: String,
    pub version: String,
    pub effects: Vec<String>,
    pub ffi: Vec<String>,
    pub unverified: Vec<String>,
    /// Publisher claim, display only.
    pub proof_obligations: u64,
    /// Publisher claim, display only.
    pub proof_proved: u64,
}

/// The kind of a grant.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum GrantKind {
    Effect(String),
    Ffi,
    Unverified,
}

/// A grant the root manifest does not hold, and the dependency path from the root to the
/// package that needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingGrant {
    pub package: String,
    pub kind: GrantKind,
    pub path: Vec<String>,
}

impl MissingGrant {
    /// The flag that grants it, as it is typed.
    fn flag(&self) -> String {
        match &self.kind {
            GrantKind::Effect(eff) => format!("--allow {}:{eff}", self.package),
            GrantKind::Ffi => format!("--trust-ffi {}", self.package),
            GrantKind::Unverified => format!("--trust-unverified {}", self.package),
        }
    }

    /// Flag order: every `--allow`, then `--trust-ffi`, then `--trust-unverified`, each by
    /// package (and effect).
    fn order_key(&self) -> (u8, &str, &str) {
        match &self.kind {
            GrantKind::Effect(eff) => (0, &self.package, eff),
            GrantKind::Ffi => (1, &self.package, ""),
            GrantKind::Unverified => (2, &self.package, ""),
        }
    }
}

/// Every registry package of a resolution, and the grants it needs that the root lacks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantReview {
    pub packages: Vec<ReviewedPackage>,
    pub missing: Vec<MissingGrant>,
}

impl GrantReview {
    /// The review of `plan`, from release records only. Only ambient effects need a grant
    /// (`Alloc` never does), as the checker enforces.
    pub fn from_plan(plan: &WorkspacePlan) -> Self {
        let paths = shortest_paths(plan);
        let mut packages = Vec::new();
        let mut missing = Vec::new();
        for pkg in plan.packages.values().filter(|p| p.registry.is_some()) {
            let declared = pkg.declared.clone().unwrap_or_default();
            let path = paths
                .get(&pkg.name)
                .cloned()
                .unwrap_or_else(|| vec![pkg.name.clone()]);
            let mut need = |kind| {
                missing.push(MissingGrant {
                    package: pkg.name.clone(),
                    kind,
                    path: path.clone(),
                })
            };
            for eff in sorted(&declared.effects) {
                if AMBIENT_EFFECTS.contains(&eff.as_str()) && !pkg.granted_effects.contains(&eff) {
                    need(GrantKind::Effect(eff));
                }
            }
            if !declared.ffi.is_empty() && !pkg.trusted_ffi {
                need(GrantKind::Ffi);
            }
            if !declared.unverified.is_empty() && !pkg.trusted_unverified {
                need(GrantKind::Unverified);
            }
            packages.push(ReviewedPackage {
                name: pkg.name.clone(),
                version: pkg.version.to_string(),
                effects: sorted(&declared.effects),
                ffi: sorted(&declared.ffi),
                unverified: sorted(&declared.unverified),
                proof_obligations: declared.proof_obligations,
                proof_proved: declared.proof_proved,
            });
        }
        missing.sort_by(|a, b| a.order_key().cmp(&b.order_key()));
        Self { packages, missing }
    }

    /// The refusal message.
    fn message(&self) -> String {
        format!(
            "registry packages need {} grant(s) that the root `trout.toml` does not hold; nothing was changed",
            self.missing.len()
        )
    }

    /// The text review. Its last line is `re-run with: <rerun>`.
    pub fn render_text(&self, rerun: &str) -> String {
        let none = |v: &[String]| {
            if v.is_empty() {
                "(none)".to_string()
            } else {
                v.join(", ")
            }
        };
        let mut out = format!("error [{CODE}]: {}\nregistry packages:\n", self.message());
        for p in &self.packages {
            out.push_str(&format!(
                "  {} {}\n    effects: {}\n    ffi: {}\n    unverified: {}\n    proofs (publisher claim, not used for decisions): {} of {} obligations proved\n",
                p.name,
                p.version,
                none(&p.effects),
                none(&p.ffi),
                none(&p.unverified),
                p.proof_proved,
                p.proof_obligations
            ));
        }
        out.push_str("missing grants:\n");
        for m in &self.missing {
            let what = match &m.kind {
                GrantKind::Effect(eff) => format!("effect `{eff}`"),
                GrantKind::Ffi => "FFI trust".to_string(),
                GrantKind::Unverified => "`@unverified` trust".to_string(),
            };
            out.push_str(&format!(
                "  {what} for `{}`, required by {}\n",
                m.package,
                m.path.join(" → ")
            ));
        }
        out.push_str(&format!("re-run with: {rerun}\n"));
        out
    }

    /// The JSON review, in the layout of the other `--json` outputs.
    pub fn to_json(&self, rerun: &str) -> JsonVal {
        let strs = |v: &[String]| JsonVal::Array(v.iter().cloned().map(JsonVal::Str).collect());
        let packages = self
            .packages
            .iter()
            .map(|p| {
                let mut claims = BTreeMap::new();
                claims.insert(
                    "proof_obligations".into(),
                    JsonVal::Int(p.proof_obligations.into()),
                );
                claims.insert("proof_proved".into(), JsonVal::Int(p.proof_proved.into()));
                let mut o = BTreeMap::new();
                o.insert("name".into(), JsonVal::Str(p.name.clone()));
                o.insert("version".into(), JsonVal::Str(p.version.clone()));
                o.insert("effects".into(), strs(&p.effects));
                o.insert("ffi".into(), strs(&p.ffi));
                o.insert("unverified".into(), strs(&p.unverified));
                o.insert("publisher_claims".into(), JsonVal::Object(claims));
                JsonVal::Object(o)
            })
            .collect();
        let missing = self
            .missing
            .iter()
            .map(|m| {
                let mut o = BTreeMap::new();
                o.insert("package".into(), JsonVal::Str(m.package.clone()));
                let kind = match &m.kind {
                    GrantKind::Effect(eff) => {
                        o.insert("effect".into(), JsonVal::Str(eff.clone()));
                        "effect"
                    }
                    GrantKind::Ffi => "ffi",
                    GrantKind::Unverified => "unverified",
                };
                o.insert("kind".into(), JsonVal::Str(kind.into()));
                o.insert("path".into(), strs(&m.path));
                o.insert("flag".into(), JsonVal::Str(m.flag()));
                JsonVal::Object(o)
            })
            .collect();
        let mut review = BTreeMap::new();
        review.insert("packages".into(), JsonVal::Array(packages));
        review.insert("missing".into(), JsonVal::Array(missing));
        let mut error = BTreeMap::new();
        error.insert("code".into(), JsonVal::Str(CODE.into()));
        error.insert("message".into(), JsonVal::Str(self.message()));
        let mut root = BTreeMap::new();
        root.insert("ok".into(), JsonVal::Bool(false));
        root.insert("error".into(), JsonVal::Object(error));
        root.insert("review".into(), JsonVal::Object(review));
        root.insert("rerun".into(), JsonVal::Str(rerun.to_string()));
        JsonVal::Object(root)
    }
}

fn sorted(v: &[String]) -> Vec<String> {
    let mut out = v.to_vec();
    out.sort();
    out.dedup();
    out
}

/// The shortest dependency path from a workspace member to every selected package,
/// members tried in name order and dependencies in name order, so paths are deterministic.
fn shortest_paths(plan: &WorkspacePlan) -> BTreeMap<String, Vec<String>> {
    let mut paths: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut queue = VecDeque::new();
    for member in &plan.member_names {
        if plan.packages.contains_key(member) && !paths.contains_key(member) {
            paths.insert(member.clone(), vec![member.clone()]);
            queue.push_back(member.clone());
        }
    }
    while let Some(name) = queue.pop_front() {
        let here = paths[&name].clone();
        for dep in plan
            .packages
            .get(&name)
            .map(|p| p.dependencies.as_slice())
            .unwrap_or_default()
        {
            if !paths.contains_key(dep) {
                let mut path = here.clone();
                path.push(dep.clone());
                paths.insert(dep.clone(), path);
                queue.push_back(dep.clone());
            }
        }
    }
    paths
}

/// The grants named by `--allow`, `--trust-ffi` and `--trust-unverified`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GrantFlags {
    /// `(package, effect)`.
    pub effects: BTreeSet<(String, String)>,
    pub ffi: BTreeSet<String>,
    pub unverified: BTreeSet<String>,
}

impl GrantFlags {
    /// Handles `args[*i]` when it is a grant flag, consuming its value; returns whether it
    /// was one.
    pub fn parse(&mut self, args: &[String], i: &mut usize) -> Result<bool, String> {
        let flag = args[*i].as_str();
        if !matches!(flag, "--allow" | "--trust-ffi" | "--trust-unverified") {
            return Ok(false);
        }
        *i += 1;
        let Some(value) = args.get(*i).filter(|v| !v.is_empty()) else {
            return Err(format!("`{flag}` requires a package name"));
        };
        match flag {
            "--allow" => {
                let Some((pkg, eff)) = value
                    .split_once(':')
                    .filter(|(p, e)| !p.is_empty() && !e.is_empty())
                else {
                    return Err(format!(
                        "[E0149] `--allow {value}`: `--allow` expects `<pkg>:<Effect>`"
                    ));
                };
                if eff != "Alloc" && !AMBIENT_EFFECTS.contains(&eff) {
                    return Err(format!(
                        "[E0149] `--allow {value}`: unknown effect `{eff}` (expected one of {})",
                        AMBIENT_EFFECTS.join(", ")
                    ));
                }
                self.effects.insert((pkg.to_string(), eff.to_string()));
            }
            "--trust-ffi" => {
                self.ffi.insert(value.clone());
            }
            _ => {
                self.unverified.insert(value.clone());
            }
        }
        Ok(true)
    }

    pub fn is_empty(&self) -> bool {
        self.effects.is_empty() && self.ffi.is_empty() && self.unverified.is_empty()
    }

    fn covers(&self, grant: &MissingGrant) -> bool {
        match &grant.kind {
            GrantKind::Effect(eff) => self.effects.contains(&(grant.package.clone(), eff.clone())),
            GrantKind::Ffi => self.ffi.contains(&grant.package),
            GrantKind::Unverified => self.unverified.contains(&grant.package),
        }
    }

    /// Every package a flag names, with the flag.
    fn named(&self) -> Vec<(String, &str)> {
        let mut out: Vec<(String, &str)> = Vec::new();
        for (pkg, eff) in &self.effects {
            out.push((format!("--allow {pkg}:{eff}"), pkg));
        }
        for pkg in &self.ffi {
            out.push((format!("--trust-ffi {pkg}"), pkg));
        }
        for pkg in &self.unverified {
            out.push((format!("--trust-unverified {pkg}"), pkg));
        }
        out
    }
}

/// The result of the early review.
pub enum Reviewed {
    /// Nothing is missing beyond the flags: the manifest text with the flags' grants
    /// written (unchanged without flags).
    Granted(String),
    /// Refused: the review has been printed.
    Refused,
}

/// Reviews the resolution of `pending_toml` (the text `manifest_path` would have) without
/// fetching any registry archive, and writes the grant flags into that text when they
/// cover every missing grant. `command` and `args` are the user's original command line,
/// for the `re-run with:` line. With `json`, a refusal is printed as JSON on stdout.
pub fn review_grants(
    manifest_path: &Path,
    pending_toml: &str,
    opts: &ResolveOptions,
    flags: &GrantFlags,
    command: &str,
    args: &[String],
    json: bool,
) -> Result<Reviewed, String> {
    let mut plan_opts = opts.clone();
    plan_opts.registry_materialize = false;
    plan_opts.write_lock = false;
    plan_opts.relock = true;
    let (path, text) = manifest_override(manifest_path, pending_toml)?;
    plan_opts.manifest_override = Some((path.clone(), text));
    let plan = plan_workspace(manifest_path, &plan_opts).map_err(|e| e.to_string())?;

    for (flag, pkg) in flags.named() {
        if !plan
            .packages
            .get(pkg)
            .is_some_and(|p| !p.is_workspace_member)
        {
            return Err(format!(
                "[{CODE}] grant flag `{flag}`: `{pkg}` is not in the resolved dependency graph"
            ));
        }
    }

    let mut review = GrantReview::from_plan(&plan);
    review.missing.retain(|m| !flags.covers(m));
    if !review.missing.is_empty() {
        let rerun = rerun_line(command, args, &review.missing);
        if json {
            println!("{}", review.to_json(&rerun).to_pretty_string());
        } else {
            eprint!("{}", review.render_text(&rerun));
        }
        return Ok(Reviewed::Refused);
    }
    if flags.is_empty() {
        return Ok(Reviewed::Granted(pending_toml.to_string()));
    }
    if plan.root_manifest_path != path {
        return Err(format!(
            "[{CODE}] grants are written to the root manifest `{}`, but this command edits `{}`; run it with `--manifest {}`",
            plan.root_manifest_path.display(),
            manifest_path.display(),
            plan.root_manifest_path.display()
        ));
    }
    write_grants(pending_toml, &plan, flags, opts.include_dev_deps)
        .map(Reviewed::Granted)
        .map_err(|e| e.to_string())
}

/// Writes exactly the flags' grants into `toml`: an effect for a dependency the root
/// manifest names goes into that entry's `allow_effects`, one for any other package into
/// `[capabilities] <pkg>`; FFI and `@unverified` trust go into `[trust].ffi` and
/// `[trust].unverified`.
fn write_grants(
    toml: &str,
    plan: &WorkspacePlan,
    flags: &GrantFlags,
    include_dev_deps: bool,
) -> Result<String, trout_check::ManifestError> {
    let mut by_pkg: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for (pkg, eff) in &flags.effects {
        by_pkg.entry(pkg).or_default().push(eff.clone());
    }
    let root = &plan.root_manifest;
    let mut sections = vec![("dependencies", &root.dependencies)];
    if include_dev_deps {
        sections.push(("dev-dependencies", &root.dev_dependencies));
    }
    let mut out = toml.to_string();
    for (pkg, effects) in by_pkg {
        let direct = sections.iter().find_map(|(section, deps)| {
            deps.values()
                .find(|d| d.target_package_name() == pkg)
                .map(|d| (*section, d))
        });
        out = match direct {
            Some((section, dep)) => {
                let mut spec = dep.clone();
                spec.allow_effects.extend(effects);
                spec.allow_effects.sort();
                spec.allow_effects.dedup();
                upsert_dependency_in_toml(&out, section, &spec)
            }
            None => grant_capabilities_in_toml(&out, pkg, &effects)?,
        };
    }
    for (unverified, pkgs) in [(false, &flags.ffi), (true, &flags.unverified)] {
        if !pkgs.is_empty() {
            let pkgs: Vec<String> = pkgs.iter().cloned().collect();
            out = grant_trust_in_toml(&out, unverified, &pkgs)?;
        }
    }
    Ok(out)
}

/// `trout <command> <args…>` followed by the flags for `missing`, in order.
fn rerun_line(command: &str, args: &[String], missing: &[MissingGrant]) -> String {
    let mut words = vec!["trout".to_string(), command.to_string()];
    words.extend(args.iter().map(|a| shell_word(a)));
    words.extend(missing.iter().map(MissingGrant::flag));
    words.join(" ")
}

/// `arg` as one shell word: as it is when it holds only plainly safe characters,
/// otherwise single-quoted.
fn shell_word(arg: &str) -> String {
    let safe = !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:@=+,%".contains(c));
    if safe {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant(package: &str, kind: GrantKind) -> MissingGrant {
        MissingGrant {
            package: package.into(),
            kind,
            path: vec!["app".into(), package.into()],
        }
    }

    #[test]
    fn rerun_line_repeats_the_arguments_and_appends_flags_in_order() {
        let args: Vec<String> = ["a", "--version", "^1.0", "--manifest", "my dir/trout.toml"]
            .map(String::from)
            .to_vec();
        let mut missing = vec![
            grant("z", GrantKind::Unverified),
            grant("b", GrantKind::Ffi),
            grant("c", GrantKind::Effect("Net".into())),
            grant("b", GrantKind::Effect("FS".into())),
        ];
        missing.sort_by(|a, b| a.order_key().cmp(&b.order_key()));
        assert_eq!(
            rerun_line("add", &args, &missing),
            "trout add a --version '^1.0' --manifest 'my dir/trout.toml' --allow b:FS --allow c:Net --trust-ffi b --trust-unverified z"
        );
        assert_eq!(shell_word("it's"), "'it'\\''s'");
    }

    #[test]
    fn flags_parse_and_refuse_bad_values() {
        let args: Vec<String> = [
            "--allow",
            "c:Net",
            "--trust-ffi",
            "b",
            "--trust-unverified",
            "z",
            "--json",
        ]
        .map(String::from)
        .to_vec();
        let mut flags = GrantFlags::default();
        let mut i = 0;
        while i < args.len() {
            let is_grant_flag = args[i] != "--json";
            assert_eq!(flags.parse(&args, &mut i).unwrap(), is_grant_flag);
            i += 1;
        }
        assert!(flags.covers(&grant("c", GrantKind::Effect("Net".into()))));
        assert!(!flags.covers(&grant("c", GrantKind::Effect("FS".into()))));
        assert!(flags.covers(&grant("b", GrantKind::Ffi)));
        assert!(!flags.covers(&grant("b", GrantKind::Unverified)));
        assert!(flags.covers(&grant("z", GrantKind::Unverified)));

        for (value, want) in [
            ("c", "expects `<pkg>:<Effect>`"),
            (":Net", "expects `<pkg>:<Effect>`"),
            ("c:Teleport", "unknown effect `Teleport`"),
        ] {
            let args = vec!["--allow".to_string(), value.to_string()];
            let err = GrantFlags::default().parse(&args, &mut 0).unwrap_err();
            assert!(err.contains(want), "{value}: {err}");
        }
        let err = GrantFlags::default()
            .parse(&["--trust-ffi".to_string()], &mut 0)
            .unwrap_err();
        assert!(err.contains("requires a package name"), "{err}");
    }
}
