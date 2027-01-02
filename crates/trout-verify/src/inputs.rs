//! Inputs read while verifying one declaration. All workspace lookups used by
//! the proof engine pass through this index, including unsuccessful lookups.
use super::*;
use std::cell::{Cell, RefCell};

#[derive(Default)]
pub(super) struct Callees<'a> {
    reads: RefCell<Option<BTreeSet<String>>>,
    files: &'a [SourceFile],
    direct: BTreeMap<String, Callee<'a>>,
    methods: BTreeMap<String, Callee<'a>>,
    /// Functions as their spec declares them, as `Spec::name`. A call through a type
    /// parameter or `dyn` can rely only on these contracts.
    spec_members: BTreeMap<String, Callee<'a>>,
    /// `Spec::name` of every implementation that no proof covers.
    unproven: BTreeSet<String>,
    records: BTreeMap<String, &'a StructDecl>,
    projections: BTreeMap<&'a str, &'a str>,
    unit_variants: BTreeSet<String>,
    /// Verified top-level functions by name.
    free: BTreeMap<String, Callee<'a>>,
    /// The body being verified, by address.
    entry: Cell<usize>,
    /// Identifiers that are local variables, for each function body.
    locals: BTreeMap<usize, &'a BTreeSet<usize>>,
    /// The resolver lowering and the checker share, over every file (test code included).
    names: trout_check::callable_keys::CallableNames,
}

fn address(body: &Block) -> usize {
    std::ptr::from_ref(body) as usize
}

impl<'a> Callees<'a> {
    pub(super) fn index(
        files: &'a [SourceFile],
        all_files: &[SourceFile],
        owners: &'a BTreeMap<String, String>,
        specs: &BTreeMap<String, &'a FnSig>,
        closures: &'a BTreeMap<String, String>,
    ) -> Self {
        // A declaration alone still imposes obligations on its callers.
        let mut callees = Callees {
            files,
            names: trout_check::callable_keys::CallableNames::index(all_files),
            ..Callees::default()
        };
        for file in files.iter().filter(|f| f.origin.is_some()) {
            for item in &file.items {
                if let TopItemKind::GhostFn(f) = &item.kind
                    && item.attrs.is_empty()
                    && let Some(field) = super::ghost::projection(f)
                {
                    callees.projections.insert(&f.sig.name, field);
                }
            }
        }
        for (name, &sig) in specs {
            let declared = Callee {
                owner: None,
                spec_closure: None,
                sig,
                body: None,
                inline: &[],
            };
            callees.spec_members.insert(name.clone(), declared);
            if !matches!(sig.params.first(), Some(Param::Receiver { .. })) {
                callees.direct.insert(name.clone(), declared);
            }
        }
        for file in files {
            for f in trout_syntax::visit::functions(file) {
                callees.locals.insert(address(&f.body), &file.local_values);
            }
        }
        for item in files.iter().flat_map(|f| &f.items) {
            if let TopItemKind::Impl(imp) = &item.kind {
                for m in &imp.members {
                    if let ImplMemberKind::Fn(f) = &m.kind
                        && item
                            .attrs
                            .iter()
                            .chain(&m.attrs)
                            .any(|a| a.name == "unverified")
                    {
                        callees.unproven.insert(member_key(&imp.path, &f.sig.name));
                    }
                }
            }
        }
        // As in MIR, a free function takes priority over a bare member alias.
        let mut free = BTreeMap::new();
        for item in files.iter().flat_map(|f| &f.items).filter(|i| {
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
                            owner: owners.get(&f.sig.name).map(String::as_str),
                            spec_closure: None,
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
                                owner: owners
                                    .get(&trout_check::callable_keys::member_symbol(
                                        imp,
                                        &f.sig.name,
                                    ))
                                    .map(String::as_str),
                                spec_closure: closures
                                    .get(&imp.path.display_str())
                                    .map(String::as_str),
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
                                let path = callees.names.static_path(imp, &f.sig.name);
                                let own = path
                                    != trout_check::callable_keys::static_call_path(
                                        imp,
                                        &f.sig.name,
                                    );
                                callees
                                    .direct
                                    .insert(if own { path } else { qname }, callee);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        callees.free = free;
        callees
    }

    fn read(&self, kind: &str, name: &str) {
        if let Some(reads) = self.reads.borrow_mut().as_mut() {
            reads.insert(format!("{kind} {name}"));
        }
    }

    pub(super) fn files(&self) -> &'a [SourceFile] {
        self.read("workspace", "");
        self.files
    }

    fn specs(&self) -> impl Iterator<Item = &'a SpecDecl> {
        self.files
            .iter()
            .flat_map(|f| &f.items)
            .filter_map(|i| match &i.kind {
                TopItemKind::Spec(s) => Some(s),
                _ => None,
            })
    }

    pub(super) fn ghost_helper(&self, sig: &FnSig, name: &str, span: Span) -> Option<&'a FnDecl> {
        // Inline contracts have no spec owner and cannot introduce spec imports.
        let spec = self.specs().find(|s| {
            s.members
                .iter()
                .any(|m| matches!(&m.kind, SpecMemberKind::FnSig(f) if std::ptr::eq(f, sig)))
        })?;
        let owner = spec.path.display_str();
        self.read(
            "ghost",
            &format!("{owner} {name} {} {}", span.start, span.end),
        );
        self.resolve_ghost(&owner, name, span)
    }

    fn resolve_ghost(&self, owner: &str, name: &str, span: Span) -> Option<&'a FnDecl> {
        let mut specs = self.specs().filter(|s| s.path.display_str() == owner);
        let spec = specs.next()?;
        if specs.next().is_some() {
            return None;
        }
        ghost::selected_helper(spec, name, span, self.files)
    }

    fn resolve(&self, name: &str) -> Option<&Callee<'a>> {
        use trout_check::callable_keys::Resolution;
        match self.names.resolve(name) {
            Resolution::Free(n) => self.free.get(n),
            Resolution::Path(p) => self.direct.get(p),
            Resolution::Ambiguous | Resolution::NotCallable => None,
        }
    }

    pub(super) fn get(&self, name: &str) -> Option<&Callee<'a>> {
        self.read("call", name);
        self.resolve(name)
    }

    pub(super) fn direct(&self, name: &str) -> Option<&Callee<'a>> {
        self.read("direct", name);
        self.direct.get(name)
    }

    pub(super) fn method(&self, name: &str) -> Option<&Callee<'a>> {
        self.read("method", name);
        self.methods.get(name)
    }

    pub(super) fn methods_named<'b>(
        &'b self,
        name: &'b str,
    ) -> impl Iterator<Item = &'b Callee<'a>> {
        self.read("methods", name);
        self.named(name)
    }

    fn named<'b>(&'b self, name: &'b str) -> impl Iterator<Item = &'b Callee<'a>> {
        self.methods
            .values()
            .chain(self.spec_members.values())
            .filter(move |f| f.sig.name == name)
    }

    /// The contract that `spec` declares for `name`, when every implementation is proven to
    /// keep it.
    pub(super) fn spec_member(&self, spec: &str, name: &str) -> Option<&Callee<'a>> {
        let key = format!("{}::{name}", spec.replace('.', "::"));
        self.read("spec", &key);
        self.declared(&key)
    }

    fn declared(&self, key: &str) -> Option<&Callee<'a>> {
        self.spec_members
            .get(key)
            .filter(|_| !self.unproven.contains(key))
    }

    /// The type whose method has this body.
    pub(super) fn receiver_type(&self, body: &Block) -> Option<&str> {
        let (key, _) = self
            .methods
            .iter()
            .find(|(_, f)| f.body.is_some_and(|b| std::ptr::eq(b, body)))?;
        self.read("method", key);
        Some(key.rsplit_once("::")?.0)
    }

    /// Starts the proof of the function with this body.
    pub(super) fn enter(&self, body: &Block) {
        self.entry.set(address(body));
    }

    /// Whether the function being verified can call itself, directly or through others.
    pub(super) fn recursive(&self, body: &'a Block) -> bool {
        let mut next = Vec::new();
        self.successors(body, &mut next);
        self.leads_back(next)
    }

    /// Whether running `f` can lead back to the function being verified. A contract is no
    /// evidence for a call that is part of its own proof, unless that recursion ends.
    pub(super) fn reaches(&self, f: &Callee<'a>) -> bool {
        self.leads_back(match f.body {
            Some(body) => vec![body],
            None if matches!(f.sig.params.first(), Some(Param::Receiver { .. })) => self
                .methods_named(&f.sig.name)
                .filter_map(|m| m.body)
                .collect(),
            None => self
                .implementations(&f.sig.name)
                .filter_map(|m| m.body)
                .collect(),
        })
    }

    fn leads_back(&self, mut pending: Vec<&'a Block>) -> bool {
        let mut seen = BTreeSet::new();
        while let Some(body) = pending.pop() {
            if address(body) == self.entry.get() {
                return true;
            }
            if seen.insert(address(body)) {
                self.successors(body, &mut pending);
            }
        }
        false
    }

    /// Every function that `body` calls or passes on. A method counts for each type that has
    /// one with this name, since the receiver's type isn't known here.
    fn successors(&self, body: &'a Block, out: &mut Vec<&'a Block>) {
        let locals = self.locals.get(&address(body)).copied();
        trout_syntax::visit::block(body, &mut |e| self.targets(e, locals, out));
    }

    /// The same for an expression in the function being verified, such as a callback.
    pub(super) fn expr_leads_back(&self, body: &Block, e: &Expr) -> bool {
        let locals = self.locals.get(&address(body)).copied();
        let mut next = Vec::new();
        trout_syntax::visit::expr(e, &mut |e| self.targets(e, locals, &mut next));
        self.leads_back(next)
    }

    fn targets(&self, e: &Expr, locals: Option<&BTreeSet<usize>>, out: &mut Vec<&'a Block>) {
        match &e.kind {
            ExprKind::Call { callee, .. } => {
                let (target, _) = vc_gen::structured::call_target(callee);
                if let ExprKind::Field { name, .. } = &target.kind {
                    out.extend(self.methods_named(name).filter_map(|m| m.body));
                }
            }
            ExprKind::Ident(name) if !locals.is_some_and(|l| l.contains(&e.span.start)) => {
                out.extend(self.get(name).and_then(|f| f.body));
            }
            ExprKind::Path(path) => match self.get(&path.display_str()) {
                Some(f) => out.extend(f.body),
                // `A::make`, where `A` is a type parameter.
                None => out.extend(
                    self.implementations(path.last_ident())
                        .filter_map(|m| m.body),
                ),
            },
            _ => {}
        }
    }

    /// Receiverless functions that specs declare.
    pub(super) fn spec_statics<'b>(
        &'b self,
        name: &'b str,
    ) -> impl Iterator<Item = &'b Callee<'a>> {
        self.read("methods", name);
        self.spec_members.values().filter(move |f| {
            f.sig.name == name && !matches!(f.sig.params.first(), Some(Param::Receiver { .. }))
        })
    }

    /// Receiverless functions that types provide for a spec.
    fn implementations<'b>(&'b self, name: &'b str) -> impl Iterator<Item = &'b Callee<'a>> {
        self.read("statics", name);
        self.direct
            .values()
            .filter(move |f| f.body.is_some() && f.sig.name == name)
    }

    pub(super) fn projected_field(&self, name: &str) -> Option<&'a str> {
        // Ordinary source identifiers cannot impersonate a bound ghost.
        if !name.starts_with("pkg__") && !name.starts_with("std__") {
            return None;
        }
        self.read("projection", name);
        self.projections.get(name).copied()
    }

    pub(super) fn record(&self, name: &str) -> Option<&'a StructDecl> {
        self.read("record", name);
        self.records.get(name).copied()
    }

    pub(super) fn is_unit_variant(&self, name: &str) -> bool {
        self.read("variant", name);
        self.unit_variants.contains(name)
    }

    // The stored list identifies the queries. Repeat each one against the
    // current linked program, including misses that might now have a binding.
    fn dependency_hash(&self, queries: &[&str], workspace: &str) -> Option<String> {
        let mut h = trout_core::Sha256::new();
        for query in queries {
            let (kind, name) = query.split_once(' ')?;
            h.update(query.as_bytes());
            h.update(b"\0");
            let mut callee = |f: &Callee<'_>| {
                // A declaration-only spec has no implementation identity. Pin
                // that lookup to the complete snapshot until one is available.
                if f.owner.is_none() {
                    h.update(workspace.as_bytes());
                }
                let value = format!("{:?}", (f.owner, f.spec_closure, f.sig, f.inline, f.body));
                h.update(&(value.len() as u64).to_be_bytes());
                h.update(value.as_bytes());
            };
            match kind {
                "call" | "direct" | "method" | "spec" => {
                    let selected = match kind {
                        "spec" => self.declared(name),
                        "call" => self.resolve(name),
                        "direct" => self.direct.get(name),
                        _ => self.methods.get(name),
                    };
                    if let Some(f) = selected {
                        callee(f);
                    } else if kind == "spec" {
                        h.update(workspace.as_bytes());
                    }
                }
                "methods" => {
                    for f in self.named(name) {
                        callee(f);
                    }
                }
                "statics" => {
                    for f in self.direct.values().filter(|f| f.sig.name == name) {
                        callee(f);
                    }
                }
                "ghost" => {
                    let fields: Vec<_> = name.split(' ').collect();
                    let [owner, helper, start, end] = fields.as_slice() else {
                        return None;
                    };
                    let span = Span::new(start.parse().ok()?, end.parse().ok()?);
                    h.update(format!("{:?}", self.resolve_ghost(owner, helper, span)).as_bytes());
                }
                "projection" => h.update(format!("{:?}", self.projections.get(name)).as_bytes()),
                "record" => h.update(format!("{:?}", self.records.get(name)).as_bytes()),
                "variant" => h.update(&[u8::from(self.unit_variants.contains(name))]),
                "workspace" if name.is_empty() => h.update(workspace.as_bytes()),
                _ => return None,
            }
            h.update(b"\0");
        }
        Some(h.finalize_hex())
    }
}

/// The verifier's selected declaration, contract and policy for one report.
pub struct VerificationInput<'a> {
    pub symbol: &'a str,
    pub closure: &'a str,
    pub package: &'a str,
    pub(super) sig: &'a FnSig,
    pub(super) decl: &'a FnDecl,
    pub(super) contracts: &'a Contracts<'a>,
    pub(super) policy: VerifierPolicy,
}

impl VerificationInput<'_> {
    /// The declaration and selected signature include the byte spans carried
    /// by diagnostics. A moved obligation must get a fresh report.
    pub fn declaration_hash(&self) -> String {
        let mut h = trout_core::Sha256::new();
        h.update(self.package.as_bytes());
        h.update(b"\0");
        h.update(self.symbol.as_bytes());
        h.update(b"\0");
        h.update(self.policy.canonical_str().as_bytes());
        h.update(format!("{:?}", self.decl).as_bytes());
        if !std::ptr::eq(self.sig, &self.decl.sig) {
            h.update(format!("{:?}", self.sig).as_bytes());
        }
        h.finalize_hex()
    }

    pub fn verify(&self) -> VerificationReport {
        let mut report = verify_fn(
            self.symbol,
            self.sig,
            self.decl,
            self.closure,
            self.contracts,
            &self.policy,
        );
        report.package = self.package.to_owned();
        for o in &mut report.obligations {
            o.message = trout_check::without_shadow_marks(&o.message);
            if let ProofStatus::Unknown { detail, .. } = &mut o.status {
                *detail = trout_check::without_shadow_marks(detail);
            }
        }
        if let ProofStatus::Unknown { detail, .. } = &mut report.overall {
            *detail = trout_check::without_shadow_marks(detail);
        }
        report
    }

    /// Keep the read set and its fingerprint inside the authenticated report.
    pub fn verify_for_cache(&self, workspace: &str) -> (VerificationReport, Option<String>) {
        let callees = &self.contracts.callees;
        callees.reads.replace(Some(BTreeSet::new()));
        let report = self.verify();
        let reads = callees.reads.take().unwrap_or_default();
        let payload = report
            .overall
            .is_proven()
            .then(|| {
                let obligations = cache::encode_obligations(&report.obligations)?;
                let queries: Vec<_> = reads.iter().map(String::as_str).collect();
                let hash = callees.dependency_hash(&queries, workspace)?;
                let mut header = vec![hash.as_str()];
                header.extend(queries);
                Some(format!("{}\n{obligations}", header.join("\t")))
            })
            .flatten();
        (report, payload)
    }

    pub fn replay(&self, payload: &str, workspace: &str) -> Option<Vec<ObligationResult>> {
        let (header, obligations) = payload.split_once('\n')?;
        let mut fields = header.split('\t');
        let hash = fields.next()?;
        let queries: Vec<_> = fields.collect();
        if self
            .contracts
            .callees
            .dependency_hash(&queries, workspace)?
            != hash
        {
            return None;
        }
        cache::decode_obligations(obligations)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_checks_negative_lookups_and_workspace_reads() {
        let original = trout_syntax::parse_source("fn caller() -> i64 { 0 }").unwrap();
        let added = trout_syntax::parse_source(
            "pub fn value() -> i64 { 1 }\npub struct Point { x: i64 }\npub enum Tag { Ready }",
        )
        .unwrap();
        let owners = BTreeMap::from([("value".to_string(), "module-value-id".to_string())]);
        let closures = BTreeMap::new();
        let original = [original];
        let changed = [original[0].clone(), added];
        let before = Contracts::index(&original, &original, &owners, &closures);
        let after = Contracts::index(&changed, &changed, &owners, &closures);
        for read in ["call value", "record Point", "variant Tag::Ready"] {
            let old = before.callees.dependency_hash(&[read], "old").unwrap();
            let new = after.callees.dependency_hash(&[read], "new").unwrap();
            assert_ne!(old, new, "{read}");
        }
        let hash =
            |reads: &[&str], workspace: &str| after.callees.dependency_hash(reads, workspace);
        assert_eq!(hash(&["call value"], "old"), hash(&["call value"], "new"));
        assert_ne!(hash(&["workspace "], "old"), hash(&["workspace "], "new"));
        assert_eq!(hash(&["unrecognized value"], "old"), None);
    }
}
