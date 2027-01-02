//! Transitive CI-baselined Specification Lock (`trout.lock.spec`) — Spec v0.1 §5.3.
//!
//! Hashes not just surface `spec` syntax, but the full transitive closure over:
//! - normalized `spec` AST
//! - resolved external and inline `ghost fn` bodies
//! - referenced `const`, `struct`/`enum` layouts and `inv` clauses
//! - imported `spec` closures
//! - `[trust]` manifest declarations
//! - verifier policy (`rlimit`, target arithmetic profile, `trout-kernel` version)

use crate::{TargetProfile, layout::TARGET_ARITH_PROFILE};
use std::collections::{BTreeMap, BTreeSet};
use trout_core::Sha256;
use trout_kernel::KERNEL_VERSION;
use trout_syntax::ast::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifierPolicy {
    pub rlimit: u64,
    pub target_arith: String,
    pub kernel_version: String,
}

impl Default for VerifierPolicy {
    fn default() -> Self {
        Self {
            rlimit: 500_000,
            target_arith: TargetProfile::host()
                .map_or(TARGET_ARITH_PROFILE, |t| t.arithmetic)
                .into(),
            kernel_version: KERNEL_VERSION.to_string(),
        }
    }
}

impl VerifierPolicy {
    pub fn for_target(target: TargetProfile) -> Self {
        Self {
            target_arith: target.arithmetic.into(),
            ..Self::default()
        }
    }

    pub fn canonical_str(&self) -> String {
        format!(
            "rlimit={};target={};kernel={}",
            self.rlimit, self.target_arith, self.kernel_version
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpecLockManifest {
    pub spec_closures: BTreeMap<String, String>,
    pub trust_modules: Vec<String>,
    pub verifier_policy: String,
    pub manifest_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockViolation {
    pub code: &'static str,
    pub message: String,
}

impl SpecLockManifest {
    pub fn to_lockfile_text(&self) -> String {
        let mut out = String::new();
        out.push_str("# Trout Transitive Spec Lock v0.1 (DO NOT EDIT IN AGENT IMPL MODE)\n");
        out.push_str(&format!("verifier_policy = \"{}\"\n", self.verifier_policy));
        out.push_str(&format!(
            "trust_modules = \"{}\"\n",
            self.trust_modules.join(",")
        ));
        for (k, v) in &self.spec_closures {
            out.push_str(&format!("spec.{k} = \"{v}\"\n"));
        }
        out.push_str(&format!("manifest_hash = \"{}\"\n", self.manifest_hash));
        out
    }

    pub fn parse_lockfile_text(src: &str) -> Result<Self, String> {
        let mut spec_closures = BTreeMap::new();
        let mut trust_modules = Vec::new();
        let mut verifier_policy = String::new();
        let mut manifest_hash = String::new();

        for line in src.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let (k, raw_v) = trimmed
                .split_once('=')
                .ok_or_else(|| format!("malformed lockfile line: {trimmed}"))?;
            let k = k.trim();
            let v = raw_v.trim().trim_matches('"').to_string();
            if k == "verifier_policy" {
                verifier_policy = v;
            } else if k == "trust_modules" {
                if !v.is_empty() {
                    trust_modules = v.split(',').map(|s| s.trim().to_string()).collect();
                    trust_modules.sort();
                }
            } else if k == "manifest_hash" {
                manifest_hash = v;
            } else if let Some(spec_name) = k.strip_prefix("spec.") {
                spec_closures.insert(spec_name.to_string(), v);
            }
        }
        Ok(Self {
            spec_closures,
            trust_modules,
            verifier_policy,
            manifest_hash,
        })
    }
}

fn strip_implementation(item: &mut TopItem) {
    fn strip(f: &mut FnDecl) {
        f.body.stmts.clear();
        f.body.tail = None;
    }
    match &mut item.kind {
        TopItemKind::Fn(f) => strip(f),
        TopItemKind::Impl(d) => {
            for m in &mut d.members {
                if let ImplMemberKind::Fn(f) = &mut m.kind {
                    strip(f);
                }
            }
        }
        _ => {}
    }
}

fn standard_import<'a, T>(
    import: &Import,
    modules: &'a BTreeMap<String, T>,
) -> Option<(&'a String, &'a T)> {
    if import.path.segments.first()?.name != "std" {
        return None;
    }
    if let Some(binding) = &import.resolved {
        return modules.get_key_value(&binding.module);
    }
    // Synthetic prelude imports and raw parser trees have no resolver metadata.
    let path = crate::stdlib::import_path(import);
    modules.get_key_value(&path).or_else(|| {
        let (parent, _) = path.rsplit_once("::")?;
        modules.get_key_value(parent)
    })
}

fn standard_closures(files: &[SourceFile], policy: &str) -> BTreeMap<String, String> {
    let standard: BTreeMap<_, _> = files
        .iter()
        .filter_map(|f| Some((f.std_module.clone()?, f)))
        .collect();
    let mut hashes = BTreeMap::new();
    for name in standard.keys() {
        let mut refs = BTreeSet::new();
        let mut queue = vec![name.clone()];
        let mut hash = Sha256::new();
        hash.update(b"trout-std-surface-v1\0");
        hash.update(policy.as_bytes());
        hash.update(b"\0");
        while let Some(n) = queue.pop() {
            if !refs.insert(n.clone()) {
                continue;
            }
            if let Some(f) = standard.get(&n) {
                queue.extend(
                    f.module_imports()
                        .filter_map(|i| standard_import(i, &standard).map(|(n, _)| n.clone())),
                );
            }
        }
        for n in refs {
            if let Some(f) = standard.get(&n) {
                hash.update(n.as_bytes());
                hash.update(b"\0");
                for item in &f.items {
                    let mut surface = item.clone();
                    strip_implementation(&mut surface);
                    hash.update(canonical_top_item(&surface).as_bytes());
                    hash.update(b"\0");
                }
            }
        }
        hashes.insert(name.clone(), format!("sha256:{}", hash.finalize_hex()));
    }
    hashes
}

const EXTERN_LOCK_PREFIX: &str = "extern:";

/// Computes the deterministic transitive Merkle lock manifest over a set of parsed Trout files.
pub fn compute_spec_lock(
    files: &[SourceFile],
    trust_modules: &[String],
    policy: &VerifierPolicy,
) -> SpecLockManifest {
    // Index all ghost functions, consts, structs, enums, and specs across the workspace
    let mut definitions = BTreeMap::<LockRead, Vec<_>>::new();
    let mut specs = BTreeMap::new();

    for f in files {
        for item in &f.items {
            let (key, kind) = match &item.kind {
                TopItemKind::GhostFn(g) => (LockRead::Value(g.sig.name.clone()), "ghost"),
                TopItemKind::Const(c) => (LockRead::Value(c.name.clone()), "const"),
                TopItemKind::Struct(s) => (LockRead::Type(s.name.clone()), "type"),
                TopItemKind::Enum(e) => (LockRead::Type(e.name.clone()), "type"),
                TopItemKind::TypeAlias(a) => (LockRead::Type(a.name.clone()), "type"),
                TopItemKind::Spec(sp) => {
                    specs.insert(sp.path.display_str(), (sp, item, f));
                    continue;
                }
                _ => continue,
            };
            definitions.entry(key).or_default().push((kind, f, item));
        }
    }

    let policy_str = policy.canonical_str();
    let mut sorted_trust = trust_modules.to_vec();
    sorted_trust.sort();
    sorted_trust.dedup();

    let mut spec_closures = standard_closures(files, &policy_str);
    let spec_names: BTreeMap<_, _> = specs
        .iter()
        .map(|(name, (sp, _, _))| (sp.path.owner_key().into_owned(), name.clone()))
        .collect();
    let mut spec_edges = BTreeMap::<String, BTreeSet<String>>::new();
    for (spec_name, (sp, item, file)) in specs {
        // The spec text already covers its own declarations. External definitions
        // are looked up by linked name. Never index another spec's private members.
        let mut closure_items: BTreeMap<String, String> = BTreeMap::new();
        let mut normalized = sp.clone();
        for member in &mut normalized.members {
            if let SpecMemberKind::Import(i) = &mut member.kind
                && let Some(binding) = &i.resolved
            {
                // Keep member attributes and visibility in the spec syntax.
                // Encode whether the path ended at a module or a declaration.
                i.alias = None;
                i.path.segments = std::iter::once(if binding.member.is_some() {
                    "item"
                } else {
                    "module"
                })
                .chain(binding.module.split("::"))
                .chain(binding.member.as_deref())
                .enumerate()
                .map(|(n, name)| PathSegment {
                    name: name.to_owned(),
                    sep: if n == 0 {
                        PathSep::None
                    } else {
                        PathSep::ColonColon
                    },
                })
                .collect();
            }
        }
        let spec_norm = canonical_top_item(&TopItem {
            // The v1 lock format serializes named specs as public surfaces.
            comments: Vec::new(),
            attrs: item.attrs.clone(),
            visibility: Visibility::Public,
            kind: TopItemKind::Spec(normalized),
            span: sp.path.span,
        });
        let mut queue = Vec::new();
        let mut visited = BTreeSet::new();
        append_lock_reads(file, item, &mut queue);
        while let Some(read) = queue.pop() {
            if !visited.insert(read.clone()) {
                continue;
            }
            if let LockRead::Type(name) = &read
                && let Some(target) = spec_names.get(name)
                && target != &spec_name
            {
                spec_edges
                    .entry(spec_name.clone())
                    .or_default()
                    .insert(target.clone());
            }
            if let Some(candidates) = definitions.get(&read) {
                let (LockRead::Type(name) | LockRead::Value(name)) = read;
                for (kind, owner, decl) in candidates {
                    let body = canonical_top_item(decl);
                    let key = if candidates.len() == 1 {
                        format!("{kind}:{name}")
                    } else {
                        // Unlinked syntax may contain several candidates. Cover
                        // them all deterministically until the binder selects one.
                        format!(
                            "{kind}:{name}:{}",
                            trout_core::sha256_prefixed(body.as_bytes())
                        )
                    };
                    closure_items.insert(key, body);
                    append_lock_reads(owner, decl, &mut queue);
                }
            }
        }

        let mut h = Sha256::new();
        h.update(b"trout-spec-closure-v1\0");
        h.update(policy_str.as_bytes());
        h.update(b"\0");
        h.update(spec_norm.as_bytes());
        h.update(b"\0");
        for import in file.imports.iter().chain(sp.imports()) {
            if let Some((module, hash)) = standard_import(import, &spec_closures) {
                closure_items.insert(format!("import:{module}"), hash.clone());
            }
        }
        for (k, v) in &closure_items {
            h.update(k.as_bytes());
            h.update(b"=");
            h.update(v.as_bytes());
            h.update(b"\0");
        }
        spec_closures.insert(spec_name.clone(), format!("sha256:{}", h.finalize_hex()));
    }

    // A trusted extern block is pinned whole (ABI, signatures, link names and its `req`/`ens`
    // guards). Workspaces without one add no entry, so their manifest hash is unchanged.
    for f in files {
        for item in &f.items {
            if let TopItemKind::ExternBlock(block) = &item.kind
                && let Some(first) = block.fns.first()
            {
                let text = canonical_top_item(item);
                spec_closures.insert(
                    format!("{EXTERN_LOCK_PREFIX}{}", first.name),
                    trout_core::sha256_prefixed(text.as_bytes()),
                );
            }
        }
    }

    // Pin each reachable spec's own hash once. A diamond or a cycle has the
    // same closure in either traversal order.
    let mut transitive = BTreeMap::new();
    for (name, edges) in &spec_edges {
        let mut seen = BTreeSet::from([name]);
        let mut pending: Vec<_> = edges.iter().collect();
        while let Some(dep) = pending.pop() {
            if seen.insert(dep)
                && let Some(next) = spec_edges.get(dep)
            {
                pending.extend(next);
            }
        }
        let mut hash = Sha256::new();
        hash.update(b"trout-linked-spec-closure-v1\0");
        for dep in seen {
            hash.update(dep.as_bytes());
            hash.update(b"\0");
            hash.update(spec_closures[dep].as_bytes());
            hash.update(b"\0");
        }
        transitive.insert(name.clone(), format!("sha256:{}", hash.finalize_hex()));
    }
    spec_closures.extend(transitive);

    let mut root = Sha256::new();
    root.update(b"trout-lock-manifest-v1\0");
    root.update(policy_str.as_bytes());
    root.update(b"\0");
    for t in &sorted_trust {
        root.update(b"trust:");
        root.update(t.as_bytes());
        root.update(b"\0");
    }
    for (k, v) in &spec_closures {
        root.update(k.as_bytes());
        root.update(b"=");
        root.update(v.as_bytes());
        root.update(b"\0");
    }
    let manifest_hash = format!("sha256:{}", root.finalize_hex());

    SpecLockManifest {
        spec_closures,
        trust_modules: sorted_trust,
        verifier_policy: policy_str,
        manifest_hash,
    }
}

/// Verifies the computed workspace lock against an independently approved CI baseline
/// (and optionally an in-workspace `trout.lock.spec` file to detect local lock tampering).
pub fn verify_against_baseline(
    computed: &SpecLockManifest,
    ci_baseline: &SpecLockManifest,
    local_lockfile: Option<&SpecLockManifest>,
) -> Vec<LockViolation> {
    let mut violations = Vec::new();

    if let Some(local) = local_lockfile
        && local != ci_baseline
    {
        violations.push(LockViolation {
            code: "L0103",
            message: "local trout.lock.spec differs from the CI-approved baseline".to_string(),
        });
    }

    if computed.trust_modules != ci_baseline.trust_modules {
        violations.push(LockViolation {
            code: "L0102",
            message: format!(
                "unapproved [trust] manifest change: workspace {:?} != CI baseline {:?}",
                computed.trust_modules, ci_baseline.trust_modules
            ),
        });
    }

    if computed.verifier_policy != ci_baseline.verifier_policy {
        violations.push(LockViolation {
            code: "L0101",
            message: format!(
                "verifier policy changed: workspace `{}` != CI baseline `{}`",
                computed.verifier_policy, ci_baseline.verifier_policy
            ),
        });
    }

    for (spec_name, base_hash) in &ci_baseline.spec_closures {
        match computed.spec_closures.get(spec_name) {
            None => violations.push(LockViolation {
                code: "L0101",
                message: format!("locked spec `{spec_name}` was removed"),
            }),
            Some(cur_hash) if cur_hash != base_hash => violations.push(LockViolation {
                code: "L0101",
                message: format!(
                    "transitive spec closure mismatch for `{spec_name}` (expected {base_hash}, got {cur_hash}; check spec clauses, referenced ghost helpers, constants, or type invariants)"
                ),
            }),
            Some(_) => {}
        }
    }

    for name in computed.spec_closures.keys() {
        if name.starts_with(EXTERN_LOCK_PREFIX) && !ci_baseline.spec_closures.contains_key(name) {
            violations.push(LockViolation {
                code: "L0101",
                message: format!(
                    "trusted extern block `{}` is not in the CI baseline",
                    &name[EXTERN_LOCK_PREFIX.len()..]
                ),
            });
        }
    }

    violations
}

fn canonical_top_item(item: &TopItem) -> String {
    let stripped = TopItem {
        comments: Vec::new(),
        attrs: item.attrs.clone(),
        visibility: item.visibility,
        kind: item.kind.clone(),
        span: item.span,
    };
    let sf = SourceFile {
        origin: None,
        unbound_values: None,
        local_values: Default::default(),
        lock_reads: Default::default(),
        std_module: None,
        bundled_std: false,
        package_id: None,
        imports: Vec::new(),
        items: vec![stripped],
        trailing_comments: Vec::new(),
    };
    trout_syntax::fmt::format_expanded_imports(&sf)
}

/// Linked inputs carry the reads observed in the declaration's lexical scope.
fn append_lock_reads(file: &SourceFile, item: &TopItem, queue: &mut Vec<LockRead>) {
    if let Some(reads) = file.lock_reads.get(&item.span.start) {
        queue.extend_from_slice(reads);
        return;
    }
    // The public syntax-only API has no module identities. Conservatively
    // include candidates at either namespace for its legacy, unlinked inputs.
    let mut names = Vec::new();
    match item.kind {
        TopItemKind::Spec(_) | TopItemKind::GhostFn(_) => {
            names = extract_word_tokens(&canonical_top_item(item));
        }
        _ => referenced_by_layout_or_const(item, &mut names),
    }
    for name in names {
        queue.push(LockRead::Type(name.clone()));
        queue.push(LockRead::Value(name));
    }
}

/// The binder has already selected the declaration for imported names. Follow
/// those complete names through field types, invariants, and initializers.
fn referenced_by_layout_or_const(item: &TopItem, out: &mut Vec<String>) {
    match &item.kind {
        TopItemKind::Const(c) => {
            type_refs(&c.ty, &[], out);
            expr_refs(&c.value, &[], out);
        }
        TopItemKind::Struct(s) => {
            for f in &s.fields {
                type_refs(&f.ty, &s.generics, out);
            }
            for inv in &s.invariants {
                expr_refs(&inv.expr, &s.generics, out);
            }
        }
        TopItemKind::Enum(e) => {
            for ty in e.variants.iter().flat_map(|v| &v.fields) {
                type_refs(ty, &e.generics, out);
            }
        }
        TopItemKind::TypeAlias(a) => {
            if let Some(ty) = &a.target {
                type_refs(ty, &a.generics, out);
            }
        }
        _ => {}
    }
}

fn type_refs(ty: &TypeExpr, generics: &[GenericParam], out: &mut Vec<String>) {
    match &ty.kind {
        TypeKind::Named { path, args, .. } => {
            let name = path.owner_key();
            if !generics.iter().any(|g| g.name == name) {
                out.push(name.into_owned());
            }
            for arg in args {
                if let TypeArg::Type(ty) = arg {
                    type_refs(ty, generics, out);
                }
            }
        }
        TypeKind::Array { elem, len } => {
            type_refs(elem, generics, out);
            expr_refs(len, generics, out);
        }
        TypeKind::Tuple(ts) => {
            for ty in ts {
                type_refs(ty, generics, out);
            }
        }
        TypeKind::Fn { params, ret, .. } => {
            for ty in params.iter().chain(ret.as_deref()) {
                type_refs(ty, generics, out);
            }
        }
        TypeKind::Dyn(path) => out.push(path.owner_key().into_owned()),
    }
}

fn expr_refs(expr: &Expr, generics: &[GenericParam], out: &mut Vec<String>) {
    trout_syntax::visit::expr(expr, &mut |e| match &e.kind {
        ExprKind::Ident(name) => out.push(name.clone()),
        ExprKind::Path(path) | ExprKind::StructLit { path, .. } => {
            out.push(path.owner_key().into_owned())
        }
        ExprKind::Cast { ty, .. } => type_refs(ty, generics, out),
        ExprKind::Bracket { items, .. } => {
            for item in items {
                if let BracketItem::Type(ty) = item {
                    type_refs(ty, generics, out);
                }
            }
        }
        _ => {}
    });
}

fn extract_word_tokens(s: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            cur.push(ch);
        } else if !cur.is_empty() {
            words.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
}
