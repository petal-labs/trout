//! Bind names in declarations, lexical scopes, contracts, patterns, and executable expressions.
use super::*;

/// Names that a function calls or passes on as callbacks: parameters with a function type,
/// closures with a name, and anything in front of an argument list. A pool also gives its name to regions and effects, so it keeps it.
fn callbacks(sig: &FnSig, body: Option<&Block>) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut fixed = BTreeSet::new();
    for p in &sig.params {
        if let Param::Named { name, ty, .. } = p {
            match ty {
                ParamType::Type(TypeExpr {
                    kind: TypeKind::Fn { .. },
                    ..
                }) => found.insert(name.clone()),
                ParamType::Type(_) => false,
                _ => fixed.insert(name.clone()),
            };
        }
    }
    if let Some(body) = body {
        trout_syntax::visit::blocks(body, &mut |b| {
            for st in &b.stmts {
                match &st.kind {
                    StmtKind::Let {
                        pattern: Pattern::Ident(name, _) | Pattern::MutIdent(name, _),
                        value,
                        ..
                    } if matches!(value.kind, ExprKind::Closure { .. }) => {
                        found.insert(name.clone());
                    }
                    StmtKind::Pool { name, .. } => {
                        fixed.insert(name.clone());
                    }
                    _ => {}
                }
            }
        });
        trout_syntax::visit::block(body, &mut |e| match &e.kind {
            ExprKind::AsyncScope { scope_var, .. } => {
                fixed.insert(scope_var.clone());
            }
            ExprKind::Call { callee, .. } => {
                if let ExprKind::Ident(name) = &callee.kind {
                    found.insert(name.clone());
                }
            }
            _ => {}
        });
    }
    &found - &fixed
}

impl Bind<'_> {
    /// Keeps a type parameter apart from a type with the same name.
    pub(super) fn mark_type(&self, name: &mut String) {
        if self.symbols.bare_types.contains(name.as_str()) {
            name.push(SHADOW);
        }
    }

    /// Keeps a callback apart from a function with the same name.
    fn mark_local(&self, name: &mut String) {
        if self.shadows.contains(name.as_str()) {
            name.push(SHADOW);
        }
    }

    fn ty(&mut self, t: &mut TypeExpr) -> Result<(), ManifestError> {
        if let TypeKind::Named { path, args, .. } = &t.kind
            && args.is_empty()
            && matches!(path.segments.as_slice(), [s] if s.name == "Self")
            && let Some(this) = &self.self_type
        {
            t.kind = this.kind.clone();
            return Ok(());
        }
        match &mut t.kind {
            TypeKind::Named { path, args, .. } => {
                self.path(path, Space::Type)?;
                for a in args {
                    if let TypeArg::Type(t) = a {
                        self.ty(t)?;
                    }
                }
            }
            TypeKind::Array { elem, len } => {
                self.ty(elem)?;
                self.expr(len)?;
            }
            TypeKind::Tuple(ts) => {
                for t in ts {
                    self.ty(t)?;
                }
            }
            TypeKind::Dyn(p) => self.path(p, Space::Type)?,
            TypeKind::Fn { params, ret, .. } => {
                for t in params {
                    self.ty(t)?;
                }
                if let Some(t) = ret {
                    self.ty(t)?;
                }
            }
        }
        Ok(())
    }
    /// Replaces a leading `Self` with the type that the current impl is for.
    fn own_path(&self, p: &mut trout_syntax::ast::Path) -> bool {
        if p.segments.first().is_some_and(|s| s.name == "Self")
            && let Some(TypeExpr {
                kind: TypeKind::Named { path, .. },
                ..
            }) = &self.self_type
        {
            p.segments.splice(..1, path.segments.iter().cloned());
            return true;
        }
        false
    }
    fn clauses(&mut self, cs: &mut [ContractClause]) -> Result<(), ManifestError> {
        for c in cs {
            self.expr(&mut c.expr)?;
        }
        Ok(())
    }
    fn generics(&mut self, gs: &mut [GenericParam]) -> Result<(), ManifestError> {
        self.type_params
            .extend(gs.iter().filter(|g| !g.is_effect).map(|g| g.name.clone()));
        for g in gs {
            if !g.is_effect {
                self.mark_type(&mut g.name);
                for bound in &mut g.bounds {
                    self.path(bound, Space::Type)?;
                }
            }
        }
        Ok(())
    }
    fn sig(&mut self, s: &mut FnSig) -> Result<(), ManifestError> {
        self.generics(&mut s.generics)?;
        for p in &mut s.params {
            if let Param::Named { name, ty, .. } = p {
                self.mark_local(name);
                if let ParamType::Type(t) = ty {
                    self.ty(t)?;
                }
            }
        }
        if let Some(t) = &mut s.ret_type {
            self.ty(t)?;
        }
        self.clauses(&mut s.contracts)
    }
    fn scoped_sig(&mut self, s: &mut FnSig, body: Option<&mut Block>) -> Result<(), ManifestError> {
        let saved = self.locals.clone();
        for p in &s.params {
            if let Param::Named { name, .. } = p {
                self.locals.insert(name.clone());
            }
        }
        let params = self.type_params.clone();
        let mut shadows = callbacks(s, body.as_deref());
        shadows.retain(|n| self.symbols.bare_functions.contains(n));
        let outer = std::mem::replace(&mut self.shadows, shadows);
        self.sig(s)?;
        if let Some(body) = body {
            self.block(body)?;
        }
        self.shadows = outer;
        self.type_params = params;
        self.locals = saved;
        Ok(())
    }
    fn function(&mut self, f: &mut FnDecl) -> Result<(), ManifestError> {
        self.scoped_sig(&mut f.sig, Some(&mut f.body))
    }
    fn pattern(&mut self, p: &mut Pattern) -> Result<(), ManifestError> {
        match p {
            Pattern::Ident(n, _) | Pattern::MutIdent(n, _) => {
                self.locals.insert(n.clone());
                self.mark_local(n);
            }
            Pattern::Variant { path, args, .. } => {
                self.path(path, Space::Value)?;
                for pat in args {
                    self.pattern(pat)?;
                }
            }
            Pattern::Tuple(ps, _) => {
                for pat in ps {
                    self.pattern(pat)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
    fn check_import_collision(
        &self,
        owner: &str,
        name: &str,
        space: Space,
        member: Span,
    ) -> Result<(), ManifestError> {
        if let Some(targets) = self.scoped_imports.and_then(|scope| scope.get(name))
            && let Some(t) = targets.iter().find(|t| {
                t.declaration
                    .as_ref()
                    .is_none_or(|d| d.kind.space() == space)
            })
        {
            return Err(error(format!(
                "{owner} import conflicts with declaration {name}: import at {}:{}..{}, declaration at {}:{}..{}",
                self.file.display(),
                t.use_span.start,
                t.use_span.end,
                self.file.display(),
                member.start,
                member.end
            )));
        }
        Ok(())
    }

    pub(super) fn item(&mut self, i: &mut TopItem) -> Result<(), ManifestError> {
        let params = self.type_params.clone();
        match &mut i.kind {
            TopItemKind::Fn(d) | TopItemKind::GhostFn(d) => {
                self.local(&mut d.sig.name, Space::Value);
                self.function(d)?;
            }
            TopItemKind::Struct(d) => {
                self.local(&mut d.name, Space::Type);
                self.generics(&mut d.generics)?;
                for f in &mut d.fields {
                    self.ty(&mut f.ty)?;
                }
                self.clauses(&mut d.invariants)?;
            }
            TopItemKind::Enum(d) => {
                for variant in &mut d.variants {
                    variant.shadows_builtin = builtin_variant_owner(&variant.name) == Some(&d.name);
                }
                self.local(&mut d.name, Space::Type);
                self.generics(&mut d.generics)?;
                for v in &mut d.variants {
                    self.local(&mut v.name, Space::Value);
                    for t in &mut v.fields {
                        self.ty(t)?;
                    }
                }
            }
            TopItemKind::TypeAlias(d) => {
                self.local(&mut d.name, Space::Type);
                self.generics(&mut d.generics)?;
                if let Some(t) = &mut d.target {
                    self.ty(t)?;
                }
            }
            TopItemKind::Const(d) => {
                self.local(&mut d.name, Space::Value);
                self.ty(&mut d.ty)?;
                self.expr(&mut d.value)?;
            }
            TopItemKind::Impl(d) => {
                let imports = self.scoped_imports.take();
                self.generics(&mut d.generics)?;
                let scope = d.path.owner_key().into_owned();
                self.path(&mut d.path, Space::Type)?;
                // A local dotted spec owns its methods even when no path suffix remains.
                if let Some(owner) = self.symbols.modules[self.module]
                    .names
                    .get(&scope)
                    .and_then(|ds| ds.iter().find(|d| d.kind == Kind::Spec))
                {
                    self.record(owner, d.path.span, 0);
                }
                self.spec_scope = scope;
                for a in &mut d.path_args {
                    if let TypeArg::Type(t) = a {
                        self.ty(t)?;
                    }
                }
                if let Some(t) = &mut d.for_type {
                    self.ty(t)?;
                }
                self.scoped_imports = imports;
                if let Some(constants) = self.symbols.modules[self.module]
                    .spec_constants
                    .get(&self.spec_scope)
                {
                    self.member_scope
                        .extend(constants.iter().map(|name| (name.clone(), d.path.clone())));
                }
                for member in &d.members {
                    let name = match &member.kind {
                        ImplMemberKind::Fn(f) if !crate::callable_keys::has_receiver(&f.sig) => {
                            &f.sig.name
                        }
                        ImplMemberKind::Const(c) => &c.name,
                        _ => continue,
                    };
                    self.check_import_collision("impl", name, Space::Value, member.span)?;
                    // Several types can implement the same spec function.
                    let owner = match (&member.kind, &d.for_type) {
                        (
                            ImplMemberKind::Fn(_),
                            Some(TypeExpr {
                                kind: TypeKind::Named { path, .. },
                                ..
                            }),
                        ) => path,
                        _ => &d.path,
                    };
                    self.member_scope.insert(name.clone(), owner.clone());
                }
                self.self_type = Some(d.receiver_type());
                for m in &mut d.members {
                    match &mut m.kind {
                        ImplMemberKind::Fn(f) | ImplMemberKind::GhostFn(f) => {
                            self.function(f)?;
                        }
                        ImplMemberKind::Const(c) => {
                            self.ty(&mut c.ty)?;
                            self.expr(&mut c.value)?;
                        }
                        ImplMemberKind::Import(i) => {
                            let t = imports
                                .and_then(|s| import_target(s, i))
                                .expect("indexed impl import");
                            if let Some(d) = &t.declaration {
                                self.record(d, i.path.span, 0);
                            }
                            t.annotate(i);
                        }
                    }
                }
                self.self_type = None;
                self.member_scope.clear();
                self.spec_scope.clear();
            }
            TopItemKind::Spec(d) => {
                let imports = self.scoped_imports.take();
                for bound in &mut d.bounds {
                    self.path(bound, Space::Type)?;
                }
                self.generics(&mut d.generics)?;
                let scope = d.path.owner_key().into_owned();
                self.path(&mut d.path, Space::Type)?;
                self.spec_scope = scope;
                self.scoped_imports = imports;
                let locals = self.locals.clone();
                let mut declared = BTreeSet::new();
                for member in &d.members {
                    let (name, space) = match &member.kind {
                        SpecMemberKind::FnSig(f) => (&f.name, Space::Value),
                        SpecMemberKind::GhostFn(f) => (&f.sig.name, Space::Value),
                        SpecMemberKind::Const(c) => (&c.name, Space::Value),
                        SpecMemberKind::TypeAlias(a) => (&a.name, Space::Type),
                        SpecMemberKind::Enum(e) => (&e.name, Space::Type),
                        SpecMemberKind::Struct(s) => (&s.name, Space::Type),
                        SpecMemberKind::Import(_) => continue,
                    };
                    if reserved(name) || !declared.insert((space, name)) {
                        return Err(error(format!(
                            "reserved or duplicate spec member {name} at {}",
                            member.span.start
                        )));
                    }
                    self.check_import_collision("spec", name, space, member.span)?;
                    if matches!(member.kind, SpecMemberKind::Const(_)) {
                        self.member_scope.insert(name.clone(), d.path.clone());
                    }
                }
                for m in &mut d.members {
                    match &mut m.kind {
                        SpecMemberKind::Const(c) => {
                            self.ty(&mut c.ty)?;
                            self.expr(&mut c.value)?;
                        }
                        SpecMemberKind::Struct(d) => {
                            d.name = nested_type(self.module, &self.spec_scope, &d.name);
                            let params = self.type_params.clone();
                            self.generics(&mut d.generics)?;
                            for field in &mut d.fields {
                                self.ty(&mut field.ty)?;
                            }
                            self.clauses(&mut d.invariants)?;
                            self.type_params = params;
                        }
                        SpecMemberKind::TypeAlias(d) => {
                            let params = self.type_params.clone();
                            self.generics(&mut d.generics)?;
                            if let Some(t) = &mut d.target {
                                self.ty(t)?;
                            }
                            self.type_params = params;
                        }
                        SpecMemberKind::Enum(d) => {
                            d.name = nested_type(self.module, &self.spec_scope, &d.name);
                            let params = self.type_params.clone();
                            self.generics(&mut d.generics)?;
                            for v in &mut d.variants {
                                for t in &mut v.fields {
                                    self.ty(t)?;
                                }
                            }
                            self.type_params = params;
                        }
                        SpecMemberKind::Import(i) => {
                            let t = self
                                .scoped_imports
                                .and_then(|s| import_target(s, i))
                                .expect("indexed spec import");
                            if let Some(d) = &t.declaration {
                                self.record(d, i.path.span, 0);
                            }
                            t.annotate(i);
                        }
                        SpecMemberKind::FnSig(s) => self.scoped_sig(s, None)?,
                        SpecMemberKind::GhostFn(f) => {
                            self.function(f)?;
                        }
                    }
                }
                d.resolved_ghosts = self
                    .references
                    .borrow()
                    .range((i.span.start, 0)..=(i.span.end, usize::MAX))
                    .filter(|(_, r)| r.declaration.kind == Kind::Ghost && r.remaining_segments == 0)
                    .map(|(&(start, end), r)| {
                        (
                            Span { start, end },
                            self.symbols.linked(
                                &r.declaration.module,
                                &r.declaration.name,
                                Space::Value,
                            ),
                        )
                    })
                    .collect();
                self.locals = locals;
                self.member_scope.clear();
                self.spec_scope.clear();
            }
            TopItemKind::ExternBlock(d) => {
                for s in &mut d.fns {
                    let linkage = self.symbols.linked(self.module, &s.name, Space::Value);
                    if linkage != s.name {
                        d.link_names
                            .insert(linkage.clone(), std::mem::replace(&mut s.name, linkage));
                    }
                    self.scoped_sig(s, None)?;
                }
            }
        }
        self.type_params = params;
        Ok(())
    }
    fn block(&mut self, b: &mut Block) -> Result<(), ManifestError> {
        let saved = self.locals.clone();
        for st in &mut b.stmts {
            match &mut st.kind {
                StmtKind::Let {
                    pattern, ty, value, ..
                } => {
                    if let Some(t) = ty {
                        self.ty(t)?;
                    }
                    self.expr(value)?;
                    self.pattern(pattern)?;
                }
                StmtKind::Pool { name, value } => {
                    self.expr(value)?;
                    self.locals.insert(name.clone());
                }
                StmtKind::Expr(value) => self.expr(value)?,
                StmtKind::Assign { target, value, .. } => {
                    self.expr(target)?;
                    self.expr(value)?;
                }
            }
        }
        if let Some(e) = &mut b.tail {
            self.expr(e)?;
        }
        self.locals = saved;
        Ok(())
    }
    fn expr(&mut self, e: &mut Expr) -> Result<(), ManifestError> {
        match &mut e.kind {
            ExprKind::Path(p) => {
                if !self.own_path(p) {
                    self.path(p, Space::Value)?;
                }
                if p.segments.len() == 1 {
                    e.kind = ExprKind::Ident(p.last_ident().into());
                }
            }
            ExprKind::Ident(n) => {
                if reserved(n)
                    && !self.symbols.modules[self.module]
                        .names
                        .get(n)
                        .is_some_and(|ds| ds.iter().any(|d| d.kind == Kind::Extern))
                {
                    return Err(error("standard symbols must be accessed through an import"));
                }
                if self.locals.contains(n) {
                    self.local_values.insert(e.span.start);
                    self.mark_local(n);
                } else {
                    let spec_member = self.local_spec_member(n, Space::Value, e.span);
                    if let Some(owner) = self.member_scope.get(n) {
                        let mut path = owner.clone();
                        path.span = e.span;
                        path.segments.push(PathSegment {
                            name: n.clone(),
                            sep: PathSep::ColonColon,
                        });
                        e.kind = ExprKind::Path(path);
                        return Ok(());
                    }
                    if spec_member {
                        return Ok(());
                    }
                    if let Some(decl) = self
                        .binding(n, Space::Value)
                        .and_then(|b| b.declaration.as_ref())
                        .or_else(|| {
                            let builtin = builtin_variant_owner(n);
                            let declarations = self.symbols.modules[self.module].names.get(n)?;
                            let mut values = declarations
                                .iter()
                                .filter(|d| d.kind.space() == Space::Value);
                            let first = values.next()?;
                            (values.next().is_none()
                                && first.enum_owner.is_some()
                                && (builtin.is_none() || first.enum_owner.as_deref() == builtin))
                                .then_some(first)
                        })
                        && let Some(path) = self.variant_path(decl, e.span)
                    {
                        self.record(decl, e.span, 0);
                        e.kind = ExprKind::Path(path);
                        return Ok(());
                    }
                    if self.binding(n, Space::Value).is_none()
                        && !self.symbols.modules[self.module]
                            .names
                            .get(n)
                            .is_some_and(|ds| ds.iter().any(|d| d.kind.space() == Space::Value))
                    {
                        self.unbound_values.insert(e.span.start);
                        if self.symbols.project_values.contains(n) {
                            return Err(error(format!(
                                "unresolved value `{n}` in {} at {}..{}; import it from its declaring module",
                                self.module, e.span.start, e.span.end
                            )));
                        }
                    }
                    self.reference(n, Space::Value, e.span);
                    if let Some(target) = self.symbols.struct_aliases.get(n) {
                        n.clone_from(target);
                    }
                }
            }
            ExprKind::Call { callee, args } => {
                self.expr(callee)?;
                for a in args {
                    self.expr(&mut a.expr)?;
                }
            }
            ExprKind::Bracket { target, items } => {
                self.expr(target)?;
                for it in items {
                    match it {
                        BracketItem::Expr(Expr {
                            kind: ExprKind::Ident(n),
                            ..
                        }) if self.type_params.contains(n) && !self.locals.contains(n) => {
                            self.mark_type(n);
                        }
                        BracketItem::Expr(e) => {
                            self.expr(e)?;
                        }
                        BracketItem::Type(t) => self.ty(t)?,
                        _ => {}
                    }
                }
            }
            ExprKind::Block(b) => self.block(b)?,
            ExprKind::If {
                cond,
                then_branch,
                else_branch,
            } => {
                self.expr(cond)?;
                self.block(then_branch)?;
                if let Some(e) = else_branch {
                    self.expr(e)?;
                }
            }
            ExprKind::Match { scrutinee, arms } => {
                self.expr(scrutinee)?;
                for a in arms {
                    let saved = self.locals.clone();
                    self.pattern(&mut a.pattern)?;
                    self.expr(&mut a.body)?;
                    self.locals = saved;
                }
            }
            ExprKind::For {
                var,
                iter,
                contracts,
                body,
            } => {
                self.expr(iter)?;
                let saved = self.locals.clone();
                self.locals.insert(var.clone());
                self.mark_local(var);
                self.clauses(contracts)?;
                self.block(body)?;
                self.locals = saved;
            }
            ExprKind::While {
                cond,
                contracts,
                body,
            } => {
                self.expr(cond)?;
                self.clauses(contracts)?;
                self.block(body)?;
            }
            ExprKind::Closure { params, body, .. } => {
                let saved = self.locals.clone();
                self.locals.extend(params.iter().cloned());
                params.iter_mut().for_each(|p| self.mark_local(p));
                self.expr(body)?;
                self.locals = saved;
            }
            ExprKind::Grouped(x)
            | ExprKind::Field { target: x, .. }
            | ExprKind::Unary { expr: x, .. }
            | ExprKind::Try(x)
            | ExprKind::Old(x)
            | ExprKind::Await(x)
            | ExprKind::Return(Some(x)) => self.expr(x)?,
            ExprKind::Quant {
                var, domain, body, ..
            } => {
                self.expr(domain)?;
                let saved = self.locals.clone();
                self.locals.insert(var.clone());
                self.mark_local(var);
                self.expr(body)?;
                self.locals = saved;
            }
            ExprKind::Binary { lhs, rhs, .. } => {
                self.expr(lhs)?;
                self.expr(rhs)?;
            }
            ExprKind::Cast { expr, ty } => {
                self.expr(expr)?;
                self.ty(ty)?;
            }
            ExprKind::StructLit { path, fields } => {
                if !self.own_path(path) {
                    self.path(path, Space::Type)?;
                }
                // A v0.3 whole-millisecond literal predates the fractional field.
                // Expand it before passing the same initializer to all consumers.
                if self
                    .symbols
                    .fractional_clock_types
                    .contains(path.last_ident())
                    && matches!(fields.as_slice(), [f] if f.name == "millis")
                {
                    let span = path.span;
                    fields.push(StructLitField {
                        name: "submillis".into(),
                        value: Expr {
                            kind: ExprKind::IntLit("0".into()),
                            span,
                        },
                        span,
                    });
                }
                for f in fields {
                    self.expr(&mut f.value)?;
                }
            }
            ExprKind::ArrayLit(es) | ExprKind::Tuple(es) => {
                for e in es {
                    self.expr(e)?;
                }
            }
            ExprKind::AsyncScope {
                pool_expr, body, ..
            } => {
                self.expr(&mut pool_expr.expr)?;
                self.block(body)?;
            }
            _ => {}
        }
        Ok(())
    }
}
