//! Package-scoped symbol binder for multi-package Trout builds.
//!
//! Rewrites dependency package declarations and cross-package `use <dep>` / `use <dep> as alias`
//! / `use <dep>::<submod>` / `use <dep>::<symbol>` references into collision-free internal
//! identifiers (`pkg__<encoded_pkg>__...`), enforcing `pub` visibility across package
//! boundaries while leaving `std::` imports for `crate::stdlib::link` and preserving C `extern`
//! symbol names.

use crate::manifest::ManifestError;
use std::collections::{BTreeMap, BTreeSet};
use trout_syntax::ast::*;

#[derive(Debug, Clone)]
pub struct BoundUnit {
    pub path: std::path::PathBuf,
    pub source: String,
    pub ast: SourceFile,
    /// `None` for the root/entry package (unmangled local symbols);
    /// `Some(module_key)` (e.g., `"math_core"` or `"math_core::ops"`) for dependency modules.
    pub module_key: Option<String>,
    /// Map of `dep_alias -> target_package_name` declared in this unit's owning package manifest.
    pub dep_aliases: BTreeMap<String, String>,
    /// Local submodule names available inside the same package (`sub_name -> module_key`).
    pub local_submodules: BTreeMap<String, String>,
}

type SymbolTable = BTreeMap<String, BTreeMap<String, bool>>;

fn bind_err(msg: impl Into<String>) -> ManifestError {
    ManifestError {
        code: "E0150",
        message: msg.into(),
    }
}

fn item_name(kind: &TopItemKind) -> Option<&str> {
    match kind {
        TopItemKind::Fn(d) | TopItemKind::GhostFn(d) => Some(&d.sig.name),
        TopItemKind::Struct(d) => Some(&d.name),
        TopItemKind::Enum(d) => Some(&d.name),
        TopItemKind::Const(d) => Some(&d.name),
        TopItemKind::TypeAlias(d) => Some(&d.name),
        TopItemKind::Spec(d) => Some(d.path.last_ident()),
        _ => None,
    }
}

fn encode_segment(s: &str) -> String {
    if s.contains("__") || s.starts_with('_') || s.ends_with('_') || s.contains('-') {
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
}

/// Encodes a package module + symbol into a deterministic internal identifier.
pub fn qualified_pkg_symbol(module_key: &str, name: &str) -> String {
    let mut parts = vec!["pkg".to_string()];
    for seg in module_key.split("::") {
        parts.push(encode_segment(seg));
    }
    parts.push(encode_segment(name));
    parts.join("__")
}

/// Decodes a `pkg__...` internal identifier back to a human-readable `pkg::symbol` display form
/// when possible (for diagnostics and `trust-audit`).
pub fn display_pkg_symbol(mangled: &str, fallback_pkg: Option<&str>) -> String {
    if let Some(rest) = mangled.strip_prefix("pkg__") {
        let parts: Vec<String> = rest.split("__").map(decode_segment).collect();
        return parts.join("::");
    }
    match fallback_pkg {
        Some(pkg) if !mangled.contains("::") => format!("{pkg}::{mangled}"),
        _ => mangled.to_string(),
    }
}

fn decode_segment(seg: &str) -> String {
    if let Some((len_s, hex)) = seg.split_once('x')
        && let Ok(expected_len) = len_s.parse::<usize>()
        && hex.len() == expected_len * 2
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        let mut bytes = Vec::with_capacity(expected_len);
        for pair in hex.as_bytes().as_chunks::<2>().0 {
            if let Ok(s) = std::str::from_utf8(pair)
                && let Ok(v) = u8::from_str_radix(s, 16)
            {
                bytes.push(v);
            }
        }
        if let Ok(decoded) = String::from_utf8(bytes) {
            return decoded;
        }
    }
    seg.to_string()
}

/// Links and rewrites all cross-package imports across `units`.
pub fn link_packages(mut units: Vec<BoundUnit>) -> Result<Vec<BoundUnit>, ManifestError> {
    let mut symbols: SymbolTable = BTreeMap::new();
    for unit in &units {
        for item in &unit.ast.items {
            if item_name(&item.kind).is_some_and(|n| n.starts_with("pkg__")) {
                return Err(bind_err("`pkg__` prefix is reserved for package symbols"));
            }
            if let TopItemKind::ExternBlock(ex) = &item.kind
                && ex.fns.iter().any(|f| f.name.starts_with("pkg__"))
            {
                return Err(bind_err("`pkg__` prefix is reserved for package symbols"));
            }
        }
        if let Some(module_key) = &unit.module_key {
            let table = symbols.entry(module_key.clone()).or_default();
            for item in &unit.ast.items {
                let mut decls: Vec<&str> = item_name(&item.kind).into_iter().collect();
                if let TopItemKind::Enum(e) = &item.kind {
                    decls.extend(e.variants.iter().map(|v| v.name.as_str()));
                }
                for name in decls {
                    if table.insert(name.to_string(), item.is_pub).is_some() {
                        return Err(bind_err(format!(
                            "duplicate declaration `{name}` in package module `{module_key}`"
                        )));
                    }
                }
            }
        }
    }

    for unit in &mut units {
        bind_unit(unit, &symbols)?;
    }

    Ok(units)
}

struct Binder<'a> {
    module_key: Option<String>,
    locals: BTreeSet<String>,
    /// Module alias -> target `module_key` (e.g., `use math_core as m` -> `m -> "math_core"`).
    module_imports: BTreeMap<String, String>,
    /// Direct symbol import (`use math_core::add` -> `add -> ("math_core", "add")`).
    symbol_imports: BTreeMap<String, (String, String)>,
    symbols: &'a SymbolTable,
}

fn import_segments(imp: &Import) -> Vec<&str> {
    imp.path.segments.iter().map(|s| s.name.as_str()).collect()
}

fn bind_unit(unit: &mut BoundUnit, symbols: &SymbolTable) -> Result<(), ManifestError> {
    let mut b = Binder {
        module_key: unit.module_key.clone(),
        locals: BTreeSet::new(),
        module_imports: BTreeMap::new(),
        symbol_imports: BTreeMap::new(),
        symbols,
    };

    for imp in &unit.ast.imports {
        let segs = import_segments(imp);
        if segs.is_empty() || segs[0] == "std" {
            continue;
        }
        // Check if import targets a declared dependency alias or a local submodule of a dep package
        let target_key = if let Some(pkg_name) = unit.dep_aliases.get(segs[0]) {
            if segs.len() == 1 {
                Some((pkg_name.clone(), None))
            } else {
                let full_mod = format!("{pkg_name}::{}", segs[1..].join("::"));
                if symbols.contains_key(&full_mod) {
                    Some((full_mod, None))
                } else {
                    // Check if last segment is an exported symbol inside the parent module
                    let parent_mod = if segs.len() == 2 {
                        pkg_name.clone()
                    } else {
                        format!("{pkg_name}::{}", segs[1..segs.len() - 1].join("::"))
                    };
                    let sym = segs[segs.len() - 1];
                    if symbols
                        .get(&parent_mod)
                        .is_some_and(|m| m.contains_key(sym))
                    {
                        Some((parent_mod, Some(sym.to_string())))
                    } else {
                        return Err(bind_err(format!(
                            "unresolved package import `{}`",
                            imp.path.display_str()
                        )));
                    }
                }
            }
        } else if let Some(local_mod_key) = unit.local_submodules.get(&segs.join("::")) {
            Some((local_mod_key.clone(), None))
        } else if segs.len() >= 2
            && let Some(local_mod_key) = unit
                .local_submodules
                .get(&segs[..segs.len() - 1].join("::"))
        {
            Some((
                local_mod_key.clone(),
                Some(segs[segs.len() - 1].to_string()),
            ))
        } else {
            None
        };

        if let Some((mod_key, maybe_sym)) = target_key {
            if let Some(sym) = maybe_sym {
                b.check_visible(&mod_key, &sym)?;
                let alias = imp.alias.clone().unwrap_or_else(|| sym.clone());
                b.symbol_imports.insert(alias, (mod_key, sym));
            } else {
                let alias = imp
                    .alias
                    .clone()
                    .unwrap_or_else(|| segs[segs.len() - 1].to_string());
                if b.module_imports.insert(alias.clone(), mod_key).is_some() {
                    return Err(bind_err(format!("duplicate module alias `{alias}`")));
                }
            }
        }
    }

    for item in &mut unit.ast.items {
        b.item(item)?;
    }
    Ok(())
}

impl Binder<'_> {
    fn check_visible(&self, module_key: &str, member: &str) -> Result<(), ManifestError> {
        let same_pkg = self
            .module_key
            .as_deref()
            .map(|m| m.split("::").next().unwrap_or(m))
            == Some(module_key.split("::").next().unwrap_or(module_key));
        let ok = self
            .symbols
            .get(module_key)
            .and_then(|syms| syms.get(member))
            .is_some_and(|is_pub| *is_pub || same_pkg);
        if !ok {
            return Err(bind_err(format!(
                "unknown or private package symbol `{module_key}::{member}`"
            )));
        }
        Ok(())
    }

    fn resolve_local_or_direct(&self, name: &mut String) {
        if let Some((mod_key, sym)) = self.symbol_imports.get(name.as_str()) {
            *name = qualified_pkg_symbol(mod_key, sym);
            return;
        }
        if let Some(module_key) = &self.module_key
            && self
                .symbols
                .get(module_key)
                .is_some_and(|m| m.contains_key(name.as_str()))
        {
            *name = qualified_pkg_symbol(module_key, name);
            return;
        }
        // Inside a dependency package, allow unqualified access to local sibling submodule exports
        if let Some(cur_mod) = &self.module_key {
            let cur_pkg = cur_mod.split("::").next().unwrap_or(cur_mod);
            for target_mod in self.module_imports.values() {
                if target_mod.split("::").next().unwrap_or(target_mod) == cur_pkg
                    && self
                        .symbols
                        .get(target_mod)
                        .is_some_and(|m| m.contains_key(name.as_str()))
                {
                    *name = qualified_pkg_symbol(target_mod, name);
                    return;
                }
            }
        }
    }

    fn path(&self, p: &mut Path) -> Result<(), ManifestError> {
        let names: Vec<&str> = p.segments.iter().map(|s| s.name.as_str()).collect();
        if names.iter().any(|s| s.starts_with("pkg__")) {
            return Err(bind_err(
                "package symbols must be accessed through a `use` import",
            ));
        }
        match names.as_slice() {
            [alias, member] if self.module_imports.contains_key(*alias) => {
                let target_mod = &self.module_imports[*alias];
                self.check_visible(target_mod, member)?;
                p.segments = vec![PathSegment {
                    name: qualified_pkg_symbol(target_mod, member),
                    sep: PathSep::None,
                }];
                Ok(())
            }
            [alias, ty_name, method_or_variant] if self.module_imports.contains_key(*alias) => {
                // e.g. `dep::MyEnum::Variant` or `dep::MyType::new`
                let target_mod = &self.module_imports[*alias];
                self.check_visible(target_mod, ty_name)?;
                let mangled_ty = qualified_pkg_symbol(target_mod, ty_name);
                if self
                    .symbols
                    .get(target_mod)
                    .is_some_and(|m| m.contains_key(*method_or_variant))
                {
                    p.segments = vec![PathSegment {
                        name: qualified_pkg_symbol(target_mod, method_or_variant),
                        sep: PathSep::None,
                    }];
                } else {
                    p.segments = vec![
                        PathSegment {
                            name: mangled_ty,
                            sep: PathSep::None,
                        },
                        PathSegment {
                            name: (*method_or_variant).to_string(),
                            sep: PathSep::ColonColon,
                        },
                    ];
                }
                Ok(())
            }
            [single] => {
                let mut name = (*single).to_string();
                self.resolve_local_or_direct(&mut name);
                p.segments[0].name = name;
                Ok(())
            }
            [first, rest @ ..] => {
                // Rewrite type qualifier like `MyEnum::Variant` or `MyStruct::new` inside a dep package
                let mut head = (*first).to_string();
                let before = head.clone();
                let single_rest = (rest.len() == 1).then(|| rest[0].to_string());
                self.resolve_local_or_direct(&mut head);
                if head != before {
                    if let Some(member) = single_rest
                        && let Some(module_key) = &self.module_key
                        && self
                            .symbols
                            .get(module_key)
                            .is_some_and(|m| m.contains_key(&member))
                    {
                        p.segments = vec![PathSegment {
                            name: qualified_pkg_symbol(module_key, &member),
                            sep: PathSep::None,
                        }];
                    } else {
                        p.segments[0].name = head;
                    }
                }
                Ok(())
            }
            [] => Ok(()),
        }
    }

    fn ty(&mut self, t: &mut TypeExpr) -> Result<(), ManifestError> {
        match &mut t.kind {
            TypeKind::Named { path, args, .. } => {
                self.path(path)?;
                for a in args {
                    if let TypeArg::Type(inner) = a {
                        self.ty(inner)?;
                    }
                }
            }
            TypeKind::Array { elem, len } => {
                self.ty(elem)?;
                self.expr(len)?;
            }
            TypeKind::Tuple(ts) => {
                for inner in ts {
                    self.ty(inner)?;
                }
            }
            TypeKind::Dyn(p) => self.path(p)?,
            TypeKind::Fn { params, ret, .. } => {
                for inner in params {
                    self.ty(inner)?;
                }
                if let Some(r) = ret {
                    self.ty(r)?;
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

    fn sig(&mut self, s: &mut FnSig) -> Result<(), ManifestError> {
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
                if let Some(mod_key) = &self.module_key {
                    d.sig.name = qualified_pkg_symbol(mod_key, &d.sig.name);
                }
                self.function(d)?;
            }
            TopItemKind::Struct(d) => {
                if let Some(mod_key) = &self.module_key {
                    d.name = qualified_pkg_symbol(mod_key, &d.name);
                }
                for f in &mut d.fields {
                    self.ty(&mut f.ty)?;
                }
                self.clauses(&mut d.invariants)?;
            }
            TopItemKind::Enum(d) => {
                if let Some(mod_key) = &self.module_key {
                    d.name = qualified_pkg_symbol(mod_key, &d.name);
                    for v in &mut d.variants {
                        v.name = qualified_pkg_symbol(mod_key, &v.name);
                    }
                }
                for v in &mut d.variants {
                    for t in &mut v.fields {
                        self.ty(t)?;
                    }
                }
            }
            TopItemKind::TypeAlias(d) => {
                if let Some(mod_key) = &self.module_key {
                    d.name = qualified_pkg_symbol(mod_key, &d.name);
                }
                if let Some(t) = &mut d.target {
                    self.ty(t)?;
                }
            }
            TopItemKind::Const(d) => {
                if let Some(mod_key) = &self.module_key {
                    d.name = qualified_pkg_symbol(mod_key, &d.name);
                }
                self.ty(&mut d.ty)?;
                self.expr(&mut d.value)?;
            }
            TopItemKind::Impl(d) => {
                self.path(&mut d.path)?;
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
                self.path(&mut d.path)?;
                for m in &mut d.members {
                    match &mut m.kind {
                        SpecMemberKind::FnSig(s) => self.sig(s)?,
                        SpecMemberKind::GhostFn(f) => self.function(f)?,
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
                    e.kind = ExprKind::Ident(p.last_ident().to_string());
                }
            }
            ExprKind::Ident(n) => {
                if n.starts_with("pkg__") {
                    return Err(bind_err(
                        "package symbols must be accessed through a `use` import",
                    ));
                }
                if !self.locals.contains(n) {
                    self.resolve_local_or_direct(n);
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
                        BracketItem::Expr(inner) => self.expr(inner)?,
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
                if let Some(el) = else_branch {
                    self.expr(el)?;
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
                for f in fields {
                    self.expr(&mut f.value)?;
                }
            }
            ExprKind::ArrayLit(es) | ExprKind::Tuple(es) => {
                for inner in es {
                    self.expr(inner)?;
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
    use std::path::PathBuf;
    use trout_syntax::parse_source;

    #[test]
    fn binds_cross_package_calls_structs_aliases_and_rejects_private_access() {
        let dep_ast = parse_source(
            "pub const BASE: i64 = 10\n\
             pub type Score = i64\n\
             pub enum Kind { Small(i64), Large }\n\
             pub struct Pair { x: i64, y: i64 }\n\
             impl Pair {\n\
                 pub fn total(self) -> i64 { self.x + self.y }\n\
             }\n\
             pub ghost fn nonneg(x: i64) -> bool { x >= 0 }\n\
             pub spec calc.api {\n\
                 pub fn make_sum(a: i64, b: i64) -> i64 ens nonneg(ret)\n\
             }\n\
             fn secret() -> i64 { 7 }\n\
             pub fn make_sum(a: i64, b: i64) -> i64 {\n\
                 let f = |v| v + BASE\n\
                 let k = Small(a)\n\
                 let mut acc = match k {\n\
                     Small(n) => f(n),\n\
                     Large => 0,\n\
                 }\n\
                 for i in 0..2 { acc += i }\n\
                 while acc < 0 { acc += 1 }\n\
                 let arr: [i64; 2] = [acc, b]\n\
                 let (t0, _t1): (i64, i64) = (arr[0], b)\n\
                 let _c = (t0 as i64) + secret()\n\
                 if a > 0 { acc + b } else { b }\n\
             }\n",
        )
        .unwrap();
        let sub_ast = parse_source("pub fn sub_val() -> i64 { 42 }\n").unwrap();
        let app_ast = parse_source(
            "use my_calc as c\n\
             use my_calc::ops\n\
             use my_calc::make_sum as sum_fn\n\
             pub fn helper(cb: fn(i64) -> c::Score, d: dyn c::api) -> (c::Pair, i64) {\n\
                 let p = c::Pair { x: 1, y: 2 }\n\
                 let k = c::Kind::Small(p.total())\n\
                 let v = match k {\n\
                     c::Kind::Small(n) => n,\n\
                     c::Kind::Large => 0,\n\
                 }\n\
                 let _ = cb(v)\n\
                 (p, sum_fn(p.x, ops::sub_val()))\n\
             }\n\
             pub fn async_check(mut tasks: TaskPool) ! Async {\n\
                 async scope(mut tasks) |s| {\n\
                     let _ = s.spawn(c::make_sum(1, 2))\n\
                     let _ = c::make_sum(1, 2).await\n\
                 }\n\
             }\n",
        )
        .unwrap();
        let linked = link_packages(vec![
            BoundUnit {
                path: PathBuf::from("my-calc/src/ops.tr"),
                source: String::new(),
                ast: sub_ast,
                module_key: Some("my-calc::ops".into()),
                dep_aliases: BTreeMap::new(),
                local_submodules: BTreeMap::new(),
            },
            BoundUnit {
                path: PathBuf::from("my-calc/src/lib.tr"),
                source: String::new(),
                ast: dep_ast,
                module_key: Some("my-calc".into()),
                dep_aliases: BTreeMap::new(),
                local_submodules: BTreeMap::from([("ops".into(), "my-calc::ops".into())]),
            },
            BoundUnit {
                path: PathBuf::from("app/src/main.tr"),
                source: String::new(),
                ast: app_ast,
                module_key: None,
                dep_aliases: BTreeMap::from([("my_calc".into(), "my-calc".into())]),
                local_submodules: BTreeMap::new(),
            },
        ])
        .unwrap();

        let formatted_dep = trout_syntax::format_file(&linked[1].ast);
        let formatted_app = trout_syntax::format_file(&linked[2].ast);
        let mangled_sum = qualified_pkg_symbol("my-calc", "make_sum");
        assert!(formatted_dep.contains(&mangled_sum));
        assert!(formatted_app.contains(&mangled_sum));
        assert_eq!(display_pkg_symbol(&mangled_sum, None), "my-calc::make_sum");
        assert_eq!(display_pkg_symbol("raw_fn", Some("dep")), "dep::raw_fn");

        // Private symbol access, reserved `pkg__` prefix, duplicate decl, and duplicate alias MUST fail
        let bad_cases = [
            (
                "fn secret() -> i64 { 1 }\n",
                "use calc\npub fn main() -> i64 { calc::secret() }\n",
            ),
            (
                "pub fn pkg__forged() -> i64 { 1 }\n",
                "pub fn main() -> i64 { 0 }\n",
            ),
            (
                "trusted extern \"C\" {\n    fn pkg__x__y() -> i64 ! FFI\n}\n",
                "pub fn main() -> i64 { 0 }\n",
            ),
            (
                "pub fn a() -> i64 { 1 }\n",
                "trusted extern \"C\" {\n    fn pkg__x__y() -> i64 ! FFI\n}\npub fn main() -> i64 { 0 }\n",
            ),
            (
                "pub fn a() -> i64 { 1 }\npub fn a() -> i64 { 2 }\n",
                "pub fn main() -> i64 { 0 }\n",
            ),
            (
                "pub fn a() -> i64 { 1 }\n",
                "use calc as x\nuse calc as x\npub fn main() -> i64 { 0 }\n",
            ),
            (
                "pub fn a() -> i64 { 1 }\n",
                "use calc::missing\npub fn main() -> i64 { 0 }\n",
            ),
            (
                "pub fn a() -> i64 { 1 }\n",
                "pub fn main() -> i64 { pkg__calc__a() }\n",
            ),
        ];
        for (dep_s, app_s) in bad_cases {
            let err = link_packages(vec![
                BoundUnit {
                    path: PathBuf::from("calc/src/lib.tr"),
                    source: String::new(),
                    ast: parse_source(dep_s).unwrap(),
                    module_key: Some("calc".into()),
                    dep_aliases: BTreeMap::new(),
                    local_submodules: BTreeMap::new(),
                },
                BoundUnit {
                    path: PathBuf::from("app/src/main.tr"),
                    source: String::new(),
                    ast: parse_source(app_s).unwrap(),
                    module_key: None,
                    dep_aliases: BTreeMap::from([("calc".into(), "calc".into())]),
                    local_submodules: BTreeMap::new(),
                },
            ])
            .unwrap_err();
            assert_eq!(err.code, "E0150");
        }
    }
}
