//! Bind standard symbols before passing the same AST to the checker, verifier and backends.
use super::*;

#[derive(Default)]
pub(super) struct Symbols {
    names: BTreeMap<String, BTreeMap<String, bool>>,
    fractional_clock_types: BTreeSet<String>,
    struct_aliases: BTreeMap<String, String>,
}
fn item_name(i: &TopItemKind) -> Option<&str> {
    match i {
        TopItemKind::Fn(d) | TopItemKind::GhostFn(d) => Some(&d.sig.name),
        TopItemKind::Struct(d) => Some(&d.name),
        TopItemKind::Enum(d) => Some(&d.name),
        TopItemKind::Const(d) => Some(&d.name),
        TopItemKind::TypeAlias(d) => Some(&d.name),
        TopItemKind::Spec(d) => Some(d.path.last_ident()),
        _ => None,
    }
}
pub(super) fn symbols(units: &[SourceUnit]) -> Result<Symbols, ManifestError> {
    let mut result = Symbols::default();
    for (_, _, file) in units {
        for i in &file.items {
            if item_name(&i.kind).is_some_and(|n| n.starts_with("std__")) {
                return Err(error("std__ is reserved for standard module symbols"));
            }
        }
        if let Some(module) = &file.std_module {
            let names = result.names.entry(module.clone()).or_default();
            for i in &file.items {
                if module == "std::clock"
                    && let TopItemKind::Struct(d) = &i.kind
                    && matches!(d.name.as_str(), "Duration" | "Instant")
                    && d.fields.iter().any(|f| f.name == "submillis")
                {
                    result
                        .fractional_clock_types
                        .insert(qualified(module, &d.name));
                }
                let mut declarations: Vec<&str> = item_name(&i.kind).into_iter().collect();
                if let TopItemKind::Enum(e) = &i.kind {
                    declarations.extend(e.variants.iter().map(|v| v.name.as_str()));
                }
                for n in declarations {
                    if names.insert(n.into(), i.is_pub).is_some() {
                        return Err(error(format!(
                            "duplicate standard declaration {module}::{n}"
                        )));
                    }
                }
            }
        }
    }
    result.struct_aliases = struct_aliases(units, &result)?;
    Ok(result)
}

// Resolve transparent aliases to concrete standard structs in their defining
// module. All later phases then see the original type, including its inherent
// methods, spec implementations, region, and linear-handle restrictions.
fn struct_aliases(
    units: &[SourceUnit],
    symbols: &Symbols,
) -> Result<BTreeMap<String, String>, ManifestError> {
    let mut structs = BTreeSet::new();
    let mut direct = BTreeMap::new();
    for (_, _, file) in units {
        let Some(module) = &file.std_module else {
            continue;
        };
        let binder = Bind::new(file, symbols)?;
        for item in &file.items {
            match &item.kind {
                TopItemKind::Struct(d) if item.is_pub && d.generics.is_empty() => {
                    structs.insert(qualified(module, &d.name));
                }
                TopItemKind::TypeAlias(d) if d.generics.is_empty() => {
                    if let Some(TypeExpr {
                        kind:
                            TypeKind::Named {
                                path,
                                args,
                                member: None,
                                region: None,
                            },
                        ..
                    }) = &d.target
                        && args.is_empty()
                    {
                        let mut target = path.clone();
                        binder.resolve_path(&mut target)?;
                        if target.segments.len() == 1 {
                            direct
                                .insert(qualified(module, &d.name), target.last_ident().to_owned());
                        }
                    }
                }
                _ => {}
            }
        }
    }
    let mut resolved = BTreeMap::new();
    for (alias, target) in &direct {
        let mut name = target;
        let mut seen = BTreeSet::new();
        while let Some(next) = direct.get(name) {
            if !seen.insert(name) {
                return Err(error(format!("cyclic standard type alias {alias}")));
            }
            name = next;
        }
        if structs.contains(name) {
            resolved.insert(alias.clone(), name.clone());
        }
    }
    Ok(resolved)
}
struct Bind<'a> {
    module: Option<String>,
    locals: BTreeSet<String>,
    imports: BTreeMap<String, String>,
    symbols: &'a Symbols,
}
fn qualified(module: &str, name: &str) -> String {
    let encoded = module
        .split("::")
        .chain(std::iter::once(name))
        .map(|s| {
            if s.contains("__") || s.starts_with('_') || s.ends_with('_') {
                format!(
                    "{}x{}",
                    s.len(),
                    s.as_bytes()
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect::<String>()
                )
            } else {
                s.to_owned()
            }
        })
        .collect::<Vec<_>>();
    encoded.join("__")
}
pub(super) fn file(ast: &mut SourceFile, symbols: &Symbols) -> Result<(), ManifestError> {
    let mut b = Bind::new(ast, symbols)?;
    for i in &mut ast.items {
        b.item(i)?;
    }
    Ok(())
}
impl<'a> Bind<'a> {
    fn new(ast: &SourceFile, symbols: &'a Symbols) -> Result<Self, ManifestError> {
        let mut b = Bind {
            module: ast.std_module.clone(),
            locals: BTreeSet::new(),
            imports: BTreeMap::new(),
            symbols,
        };
        for i in &ast.imports {
            let n = import_path(i);
            // An implicit prelude import contributes its module to the dependency graph.
            // Only explicit imports introduce aliases into the source namespace.
            if !n.starts_with("std::") || i.span.end == 0 {
                continue;
            }
            let alias = i.alias.as_deref().unwrap_or(i.path.last_ident());
            if b.imports.insert(alias.into(), n).is_some() {
                return Err(error(format!("duplicate module alias {alias}")));
            }
        }
        Ok(b)
    }

    fn local(&self, n: &mut String) {
        if let Some(module) = &self.module
            && self.symbols.names[module].contains_key(n)
        {
            *n = qualified(module, n)
        }
    }
    fn path(&self, p: &mut trout_syntax::ast::Path) -> Result<(), ManifestError> {
        self.resolve_path(p)?;
        if let Some(head) = p.segments.first_mut()
            && let Some(target) = self.symbols.struct_aliases.get(&head.name)
        {
            head.name.clone_from(target);
        }
        Ok(())
    }
    fn resolve_path(&self, p: &mut trout_syntax::ast::Path) -> Result<(), ManifestError> {
        let names: Vec<_> = p.segments.iter().map(|s| s.name.as_str()).collect();
        if names.iter().any(|s| s.starts_with("std__")) {
            return Err(error("standard symbols must be accessed through an import"));
        }
        let (module, member) = match (names.as_slice(), fmt_member(p)) {
            ([alias, enum_name, var_name], _) if self.imports.contains_key(*alias) => {
                let module = self.imports[*alias].clone();
                let allowed = |name: &str| {
                    self.symbols
                        .names
                        .get(&module)
                        .and_then(|symbols| symbols.get(name))
                        .is_some_and(|public| *public || self.module.as_ref() == Some(&module))
                };
                if !allowed(enum_name) {
                    return Err(error(format!(
                        "unknown or private standard symbol {module}::{enum_name}"
                    )));
                }
                if !allowed(var_name) {
                    return Err(error(format!(
                        "unknown or private standard symbol {module}::{var_name}"
                    )));
                }
                p.segments = vec![
                    PathSegment {
                        name: qualified(&module, enum_name),
                        sep: PathSep::ColonColon,
                    },
                    PathSegment {
                        name: qualified(&module, var_name),
                        sep: PathSep::None,
                    },
                ];
                return Ok(());
            }
            ([alias, n], _) if self.imports.contains_key(*alias) => {
                (self.imports[*alias].clone(), *n)
            }
            (_, Some(member)) => ("std::fmt".into(), member),
            ([s], _) => {
                let mut name = (*s).to_string();
                self.local(&mut name);
                p.segments[0].name = name;
                return Ok(());
            }
            ([enum_name, var_name], _)
                if self.module.as_ref().is_some_and(|m| {
                    self.symbols.names[m].contains_key(*enum_name)
                        && self.symbols.names[m].contains_key(*var_name)
                }) =>
            {
                let mut en = (*enum_name).to_string();
                let mut vn = (*var_name).to_string();
                self.local(&mut en);
                self.local(&mut vn);
                p.segments[0].name = en;
                p.segments[1].name = vn;
                return Ok(());
            }
            (["std", rest @ .., n], _) => {
                let module = format!("std::{}", rest.join("::"));
                if !self.imports.values().any(|x| x == &module)
                    && self.module.as_ref() != Some(&module)
                {
                    return Err(error(format!("missing use {module}")));
                }
                (module, *n)
            }
            _ => return Ok(()),
        };
        if !self
            .symbols
            .names
            .get(&module)
            .and_then(|symbols| symbols.get(member))
            .is_some_and(|public| *public || self.module.as_ref() == Some(&module))
        {
            return Err(error(format!(
                "unknown or private standard symbol {module}::{member}"
            )));
        }
        p.segments = vec![PathSegment {
            name: qualified(&module, member),
            sep: PathSep::None,
        }];
        Ok(())
    }
    fn ty(&mut self, t: &mut TypeExpr) -> Result<(), ManifestError> {
        match &mut t.kind {
            TypeKind::Named { path, args, .. } => {
                self.path(path)?;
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
            TypeKind::Dyn(p) => self.path(p)?,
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
    fn clauses(&mut self, cs: &mut [ContractClause]) -> Result<(), ManifestError> {
        for c in cs {
            self.expr(&mut c.expr)?;
        }
        Ok(())
    }
    fn generics(&mut self, gs: &mut [GenericParam]) -> Result<(), ManifestError> {
        for g in gs {
            if !g.is_effect {
                for bound in &mut g.bounds {
                    self.path(bound)?;
                }
            }
        }
        Ok(())
    }
    fn sig(&mut self, s: &mut FnSig) -> Result<(), ManifestError> {
        self.generics(&mut s.generics)?;
        for p in &mut s.params {
            if let Param::Named {
                ty: ParamType::Type(t),
                ..
            } = p
            {
                self.ty(t)?;
            }
        }
        if let Some(t) = &mut s.ret_type {
            self.ty(t)?;
        }
        self.clauses(&mut s.contracts)
    }
    fn function(&mut self, f: &mut FnDecl) -> Result<(), ManifestError> {
        let saved = self.locals.clone();
        for p in &f.sig.params {
            if let Param::Named { name, .. } = p {
                self.locals.insert(name.clone());
            }
        }
        self.sig(&mut f.sig)?;
        self.block(&mut f.body)?;
        self.locals = saved;
        Ok(())
    }
    fn pattern(&mut self, p: &mut Pattern) -> Result<(), ManifestError> {
        match p {
            Pattern::Ident(n, _) | Pattern::MutIdent(n, _) => {
                self.locals.insert(n.clone());
            }
            Pattern::Variant { path, args, .. } => {
                self.path(path)?;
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
    fn item(&mut self, i: &mut TopItem) -> Result<(), ManifestError> {
        match &mut i.kind {
            TopItemKind::Fn(d) | TopItemKind::GhostFn(d) => {
                self.local(&mut d.sig.name);
                self.function(d)?;
            }
            TopItemKind::Struct(d) => {
                self.local(&mut d.name);
                self.generics(&mut d.generics)?;
                for f in &mut d.fields {
                    self.ty(&mut f.ty)?;
                }
                self.clauses(&mut d.invariants)?;
            }
            TopItemKind::Enum(d) => {
                self.local(&mut d.name);
                self.generics(&mut d.generics)?;
                for v in &mut d.variants {
                    self.local(&mut v.name);
                    for t in &mut v.fields {
                        self.ty(t)?;
                    }
                }
            }
            TopItemKind::TypeAlias(d) => {
                self.local(&mut d.name);
                self.generics(&mut d.generics)?;
                if let Some(t) = &mut d.target {
                    self.ty(t)?;
                }
            }
            TopItemKind::Const(d) => {
                self.local(&mut d.name);
                self.ty(&mut d.ty)?;
                self.expr(&mut d.value)?;
            }
            TopItemKind::Impl(d) => {
                self.generics(&mut d.generics)?;
                self.path(&mut d.path)?;
                for a in &mut d.path_args {
                    if let TypeArg::Type(t) = a {
                        self.ty(t)?;
                    }
                }
                if let Some(t) = &mut d.for_type {
                    self.ty(t)?;
                }
                for m in &mut d.members {
                    match &mut m.kind {
                        ImplMemberKind::Fn(f) | ImplMemberKind::GhostFn(f) => {
                            self.function(f)?;
                        }
                        ImplMemberKind::Const(c) => self.expr(&mut c.value)?,
                        _ => {}
                    }
                }
            }
            TopItemKind::Spec(d) => {
                self.generics(&mut d.generics)?;
                self.path(&mut d.path)?;
                for m in &mut d.members {
                    match &mut m.kind {
                        SpecMemberKind::FnSig(s) => self.sig(s)?,
                        SpecMemberKind::GhostFn(f) => {
                            self.function(f)?;
                        }
                        _ => {}
                    }
                }
            }
            TopItemKind::ExternBlock(d) => {
                for s in &mut d.fns {
                    self.sig(s)?;
                }
            }
        }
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
                self.path(p)?;
                if p.segments.len() == 1 {
                    e.kind = ExprKind::Ident(p.last_ident().into());
                }
            }
            ExprKind::Ident(n) => {
                if n.starts_with("std__") {
                    return Err(error("standard symbols must be accessed through an import"));
                }
                if !self.locals.contains(n) {
                    self.local(n);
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
            ExprKind::Closure { params, body } => {
                let saved = self.locals.clone();
                self.locals.extend(params.iter().cloned());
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
            ExprKind::Binary { lhs, rhs, .. }
            | ExprKind::Quant {
                domain: lhs,
                body: rhs,
                ..
            } => {
                self.expr(lhs)?;
                self.expr(rhs)?;
            }
            ExprKind::Cast { expr, ty } => {
                self.expr(expr)?;
                self.ty(ty)?;
            }
            ExprKind::StructLit { path, fields } => {
                self.path(path)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn module(name: &str, source: &str) -> SourceUnit {
        let mut file = parse_source(source).unwrap();
        file.std_module = Some(name.into());
        (PathBuf::new(), source.into(), file)
    }

    #[test]
    fn chained_struct_aliases_bind_to_the_original_declaration() {
        let units = [
            module("std::storage", "pub struct Handle { n: i64 }"),
            module(
                "std::io",
                "use std::storage as s\npub type Handle = s::Handle",
            ),
            module("std::api", "use std::io\npub type Reader = io::Handle"),
        ];
        let symbols = symbols(&units).unwrap();
        let mut consumer =
            parse_source("use std::api\nfn me(r: api::Reader) -> api::Reader { r }").unwrap();
        file(&mut consumer, &symbols).unwrap();
        let TopItemKind::Fn(f) = &consumer.items[0].kind else {
            panic!()
        };
        let Some(TypeExpr {
            kind: TypeKind::Named { path, .. },
            ..
        }) = &f.sig.ret_type
        else {
            panic!()
        };
        assert_eq!(path.last_ident(), "std__storage__Handle");
    }

    #[test]
    fn aliases_check_visibility_and_reject_cycles() {
        let units = [
            module("std::storage", "struct Hidden { n: i64 }"),
            module(
                "std::io",
                "use std::storage\npub type Handle = storage::Hidden",
            ),
        ];
        assert!(
            symbols(&units)
                .err()
                .unwrap()
                .message
                .contains("private standard symbol std::storage::Hidden")
        );
        let cycle = module("std::io", "pub type A = B\npub type B = A");
        assert!(
            symbols(&[cycle])
                .err()
                .unwrap()
                .message
                .contains("cyclic standard type alias")
        );
    }
}
