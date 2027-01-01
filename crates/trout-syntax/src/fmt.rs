//! Zero-config canonical formatter (`trout fmt`) for Trout v0.1 ASTs.

use crate::ast::*;

pub fn format_file(file: &SourceFile) -> String {
    format_import_style(file, true)
}

/// Canonical semantic text for hashes. Grouping is a source-layout choice.
pub fn format_expanded_imports(file: &SourceFile) -> String {
    format_import_style(file, false)
}

/// Like [`format_file`], but keeps `\u{...}` and `\xNN` escapes the way `src` spells them.
pub fn format_source(file: &SourceFile, src: &str) -> String {
    format_with(
        file,
        Formatter {
            source: Some(src),
            ..Formatter::new()
        },
    )
}

/// Whether a quoted literal uses `\u` or `\x`, skipping escaped backslashes.
fn has_code_point_escape(literal: &str) -> bool {
    let mut chars = literal.chars();
    while let Some(c) = chars.next() {
        if c == '\\' && matches!(chars.next(), Some('u' | 'x')) {
            return true;
        }
    }
    false
}

fn same_group(a: Option<&Import>, b: Option<&Import>) -> bool {
    matches!((a.and_then(|i| i.group.as_ref()), b.and_then(|i| i.group.as_ref())),
             (Some(a), Some(b)) if std::sync::Arc::ptr_eq(a, b))
}

fn format_import_style(file: &SourceFile, groups: bool) -> String {
    format_with(
        file,
        Formatter {
            groups,
            ..Formatter::new()
        },
    )
}

fn format_with(file: &SourceFile, mut f: Formatter<'_>) -> String {
    let groups = f.groups;
    for (idx, imports) in file
        .imports
        .chunk_by(|a, b| groups && same_group(Some(a), Some(b)))
        .enumerate()
    {
        if idx > 0 {
            f.out.push('\n');
        }
        f.fmt_imports(&imports[0], imports.iter());
    }
    if !file.imports.is_empty() && !file.items.is_empty() {
        f.out.push('\n');
    }
    for (idx, item) in file.items.iter().enumerate() {
        if idx > 0 {
            f.out.push('\n');
        }
        f.fmt_top_item(item);
    }
    for c in &file.trailing_comments {
        f.write_indent();
        f.out.push_str(c);
        f.out.push('\n');
    }
    f.out
}

/// Canonical type spelling without source spans or trivia.
pub fn format_type(ty: &TypeExpr) -> String {
    let mut formatter = Formatter::new();
    formatter.fmt_type(ty);
    formatter.out
}

struct Formatter<'a> {
    source: Option<&'a str>,
    out: String,
    indent: usize,
    groups: bool,
}

impl Formatter<'_> {
    fn new() -> Self {
        Self {
            source: None,
            out: String::new(),
            indent: 0,
            groups: true,
        }
    }

    fn write_indent(&mut self) {
        for _ in 0..self.indent {
            self.out.push_str("    ");
        }
    }

    fn fmt_comments(&mut self, comments: &[String]) {
        for c in comments {
            self.write_indent();
            self.out.push_str(c);
            self.out.push('\n');
        }
    }

    fn fmt_attrs(&mut self, attrs: &[Attr]) {
        for attr in attrs {
            self.write_indent();
            self.out.push('@');
            self.out.push_str(&attr.name);
            if !attr.args.is_empty() {
                self.out.push('(');
                for (i, a) in attr.args.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    self.fmt_expr(a);
                }
                self.out.push(')');
            }
            self.out.push('\n');
        }
    }

    fn fmt_imports<'a>(
        &mut self,
        first: &Import,
        members: impl Iterator<Item = &'a Import> + Clone,
    ) {
        let keyword = if first.reexport { "pub use " } else { "use " };
        if let Some(g) = first.group.as_ref().filter(|_| self.groups) {
            self.fmt_comments(&g.comments);
            self.write_indent();
            let prefix = g.prefix.display_str();
            self.out.push_str(keyword);
            self.out.push_str(&prefix);
            self.out.push_str("::{");
            let width = self.indent * 4
                + keyword.len()
                + prefix.len()
                + 2
                + members
                    .clone()
                    .map(|m| {
                        m.path.last_ident().len() + m.alias.as_ref().map_or(0, |a| a.len() + 4) + 2
                    })
                    .sum::<usize>();
            let multiline = width > 88
                || !g.trailing_comments.is_empty()
                || members.clone().any(|m| !m.comments.is_empty());
            if multiline {
                self.out.push('\n');
                self.indent += 1;
            }
            for (n, member) in members.enumerate() {
                if multiline {
                    self.fmt_comments(&member.comments);
                    self.write_indent();
                } else if n != 0 {
                    self.out.push_str(", ");
                }
                self.out.push_str(member.path.last_ident());
                self.fmt_alias(member);
                if multiline {
                    self.out.push_str(",\n");
                }
            }
            if multiline {
                self.fmt_comments(&g.trailing_comments);
                self.indent -= 1;
                self.write_indent();
            }
            self.out.push_str("}\n");
        } else {
            self.fmt_comments(&first.comments);
            self.write_indent();
            self.out.push_str(keyword);
            self.out.push_str(&first.path.display_str());
            self.fmt_alias(first);
            self.out.push('\n');
        }
    }

    fn fmt_alias(&mut self, imp: &Import) {
        if let Some(alias) = &imp.alias {
            self.out.push_str(" as ");
            self.out.push_str(alias);
        }
    }

    fn fmt_top_item(&mut self, item: &TopItem) {
        self.fmt_comments(&item.comments);
        self.fmt_attrs(&item.attrs);
        self.write_indent();
        self.out.push_str(item.visibility.prefix());
        match &item.kind {
            TopItemKind::Spec(s) => self.fmt_spec(s),
            TopItemKind::Impl(i) => self.fmt_impl(i),
            TopItemKind::Fn(f) => self.fmt_fn_decl(f, false),
            TopItemKind::GhostFn(f) => self.fmt_fn_decl(f, true),
            TopItemKind::Struct(s) => self.fmt_struct(s),
            TopItemKind::Enum(e) => self.fmt_enum(e),
            TopItemKind::TypeAlias(t) => self.fmt_type_alias(t),
            TopItemKind::Const(c) => self.fmt_const(c),
            TopItemKind::ExternBlock(ex) => self.fmt_extern(ex),
        }
        self.out.push('\n');
    }

    fn fmt_generics(&mut self, generics: &[GenericParam]) {
        if generics.is_empty() {
            return;
        }
        self.out.push('[');
        for (i, g) in generics.iter().enumerate() {
            if i > 0 {
                self.out.push_str(", ");
            }
            if g.is_effect {
                self.out.push('!');
            }
            self.out.push_str(&g.name);
            if !g.bounds.is_empty() {
                self.out.push_str(": ");
                for (j, b) in g.bounds.iter().enumerate() {
                    if j > 0 {
                        self.out.push_str(" + ");
                    }
                    self.out.push_str(&b.display_str());
                }
            }
        }
        self.out.push(']');
    }

    fn fmt_spec(&mut self, spec: &SpecDecl) {
        self.out.push_str("spec ");
        self.out.push_str(&spec.path.display_str());
        self.fmt_generics(&spec.generics);
        if !spec.bounds.is_empty() {
            self.out.push_str(" : ");
            for (i, b) in spec.bounds.iter().enumerate() {
                if i > 0 {
                    self.out.push_str(", ");
                }
                self.out.push_str(&b.display_str());
            }
        }
        self.out.push_str(" {\n");
        self.indent += 1;
        let groups = self.groups;
        for (idx, chunk) in spec
            .members
            .chunk_by(|a, b| groups && same_group(a.kind.as_import(), b.kind.as_import()))
            .enumerate()
        {
            let m = &chunk[0];
            if idx > 0 {
                self.out.push('\n');
            }
            self.fmt_comments(&m.comments);
            self.fmt_attrs(&m.attrs);
            match &m.kind {
                SpecMemberKind::Import(imp) => {
                    self.fmt_imports(imp, chunk.iter().filter_map(|m| m.kind.as_import()));
                    continue;
                }
                _ => {
                    self.write_indent();
                    self.out.push_str(m.visibility.prefix());
                }
            }
            match &m.kind {
                SpecMemberKind::Import(_) => unreachable!(),
                SpecMemberKind::FnSig(sig) => self.fmt_fn_sig(sig, false),
                SpecMemberKind::GhostFn(f) => self.fmt_fn_decl(f, true),
                SpecMemberKind::Struct(s) => self.fmt_struct(s),
                SpecMemberKind::Enum(e) => self.fmt_enum(e),
                SpecMemberKind::TypeAlias(t) => self.fmt_type_alias(t),
                SpecMemberKind::Const(c) => self.fmt_const(c),
            }
            self.out.push('\n');
        }
        self.indent -= 1;
        self.write_indent();
        self.out.push('}');
    }

    fn fmt_impl(&mut self, imp: &ImplDecl) {
        self.out.push_str("impl");
        self.fmt_generics(&imp.generics);
        self.out.push(' ');
        self.out.push_str(&imp.path.display_str());
        self.fmt_type_args(&imp.path_args);
        if let Some(ft) = &imp.for_type {
            self.out.push_str(" for ");
            self.fmt_type(ft);
        }
        self.out.push_str(" {\n");
        self.indent += 1;
        let groups = self.groups;
        for (idx, chunk) in imp
            .members
            .chunk_by(|a, b| groups && same_group(a.kind.as_import(), b.kind.as_import()))
            .enumerate()
        {
            let m = &chunk[0];
            if idx > 0 {
                self.out.push('\n');
            }
            self.fmt_comments(&m.comments);
            self.fmt_attrs(&m.attrs);
            match &m.kind {
                ImplMemberKind::Import(im) => {
                    self.fmt_imports(im, chunk.iter().filter_map(|m| m.kind.as_import()));
                    continue;
                }
                _ => {
                    self.write_indent();
                    self.out.push_str(m.visibility.prefix());
                }
            }
            match &m.kind {
                ImplMemberKind::Import(_) => unreachable!(),
                ImplMemberKind::Fn(f) => self.fmt_fn_decl(f, false),
                ImplMemberKind::GhostFn(f) => self.fmt_fn_decl(f, true),
                ImplMemberKind::Const(c) => self.fmt_const(c),
            }
            self.out.push('\n');
        }
        self.indent -= 1;
        self.write_indent();
        self.out.push('}');
    }

    fn fmt_extern(&mut self, ex: &ExternBlock) {
        self.out.push_str("trusted extern \"");
        self.out.push_str(&ex.abi);
        self.out.push_str("\" {\n");
        self.indent += 1;
        for sig in &ex.fns {
            self.write_indent();
            if let Some(vis) = ex.visibility.get(&sig.span.start) {
                self.out.push_str(vis.prefix());
            }
            self.fmt_fn_sig(sig, false);
            self.out.push('\n');
        }
        self.indent -= 1;
        self.write_indent();
        self.out.push('}');
    }

    fn fmt_fn_sig(&mut self, sig: &FnSig, is_ghost: bool) {
        if is_ghost {
            self.out.push_str("ghost ");
        }
        self.out.push_str("fn ");
        self.out.push_str(&sig.name);
        self.fmt_generics(sig.declared_generics());
        self.out.push('(');
        for (i, p) in sig.params.iter().enumerate() {
            if i > 0 {
                self.out.push_str(", ");
            }
            self.fmt_param(p);
        }
        self.out.push(')');
        if let Some(rt) = &sig.ret_type {
            self.out.push_str(" -> ");
            self.fmt_type(rt);
        }
        if !sig.effects.is_empty() {
            self.out.push_str(" ! ");
            self.fmt_effects(&sig.effects);
        }
        for c in &sig.contracts {
            self.out.push('\n');
            self.write_indent();
            self.out.push_str("  ");
            self.fmt_contract(c);
        }
    }

    fn fmt_fn_decl(&mut self, f: &FnDecl, is_ghost: bool) {
        self.fmt_fn_sig(&f.sig, is_ghost);
        if !f.sig.contracts.is_empty() {
            self.out.push('\n');
            self.write_indent();
        } else {
            self.out.push(' ');
        }
        self.fmt_block(&f.body);
    }

    fn fmt_param(&mut self, p: &Param) {
        match p {
            Param::Receiver { mode, .. } => {
                self.fmt_mode(*mode);
                self.out.push_str("self");
            }
            Param::Named { mode, name, ty, .. } => {
                self.fmt_mode(*mode);
                self.out.push_str(name);
                self.out.push_str(": ");
                match ty {
                    ParamType::StackPool => self.out.push_str("@stack"),
                    ParamType::Type(t) => self.fmt_type(t),
                }
            }
        }
    }

    fn fmt_mode(&mut self, mode: ParamMode) {
        match mode {
            ParamMode::In => {}
            ParamMode::Mut => self.out.push_str("mut "),
            ParamMode::Move => self.out.push_str("move "),
        }
    }

    fn fmt_effects(&mut self, effects: &[EffectSpec]) {
        for (i, e) in effects.iter().enumerate() {
            if i > 0 {
                self.out.push_str(", ");
            }
            self.out.push_str(&e.name);
            if let Some(a) = &e.arg {
                self.out.push('(');
                self.out.push_str(a);
                self.out.push(')');
            }
        }
    }

    fn fmt_contract(&mut self, c: &ContractClause) {
        match c.kind {
            ContractKind::Req => self.out.push_str("req "),
            ContractKind::Ens => self.out.push_str("ens "),
            ContractKind::Inv => self.out.push_str("inv "),
            ContractKind::Dec => self.out.push_str("dec "),
        }
        self.fmt_expr(&c.expr);
    }

    fn fmt_struct(&mut self, s: &StructDecl) {
        self.out.push_str("struct ");
        self.out.push_str(&s.name);
        self.fmt_generics(&s.generics);
        if let Some(r) = &s.region {
            self.out.push_str(" @");
            self.out.push_str(r);
        }
        self.out.push_str(" {\n");
        self.indent += 1;
        for f in &s.fields {
            self.write_indent();
            self.out.push_str(f.visibility.prefix());
            self.out.push_str(&f.name);
            self.out.push_str(": ");
            self.fmt_type(&f.ty);
            self.out.push_str(",\n");
        }
        for inv in &s.invariants {
            self.write_indent();
            self.fmt_contract(inv);
            self.out.push('\n');
        }
        self.indent -= 1;
        self.write_indent();
        self.out.push('}');
    }

    fn fmt_enum(&mut self, e: &EnumDecl) {
        self.out.push_str("enum ");
        self.out.push_str(&e.name);
        self.fmt_generics(&e.generics);
        if let Some(r) = &e.region {
            self.out.push_str(" @");
            self.out.push_str(r);
        }
        self.out.push_str(" {\n");
        self.indent += 1;
        for v in &e.variants {
            self.write_indent();
            self.out.push_str(&v.name);
            if !v.fields.is_empty() {
                self.out.push('(');
                for (i, f) in v.fields.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    self.fmt_type(f);
                }
                self.out.push(')');
            }
            self.out.push_str(",\n");
        }
        self.indent -= 1;
        self.write_indent();
        self.out.push('}');
    }

    fn fmt_type_alias(&mut self, t: &TypeAliasDecl) {
        self.out.push_str("type ");
        self.out.push_str(&t.name);
        self.fmt_generics(&t.generics);
        if let Some(target) = &t.target {
            self.out.push_str(" = ");
            self.fmt_type(target);
        }
    }

    fn fmt_const(&mut self, c: &ConstDecl) {
        self.out.push_str("const ");
        self.out.push_str(&c.name);
        self.out.push_str(": ");
        self.fmt_type(&c.ty);
        self.out.push_str(" = ");
        self.fmt_expr(&c.value);
    }

    fn fmt_type_args(&mut self, args: &[TypeArg]) {
        if args.is_empty() {
            return;
        }
        self.out.push('[');
        for (i, a) in args.iter().enumerate() {
            if i > 0 {
                self.out.push_str(", ");
            }
            match a {
                TypeArg::Type(ty) => self.fmt_type(ty),
                TypeArg::Effect(e) => {
                    self.out.push('!');
                    self.out.push_str(&e.name);
                }
            }
        }
        self.out.push(']');
    }

    fn fmt_type(&mut self, t: &TypeExpr) {
        match &t.kind {
            TypeKind::Named {
                path,
                args,
                member,
                region,
            } => {
                self.out.push_str(&path.display_str());
                self.fmt_type_args(args);
                if let Some(m) = member {
                    self.out.push('.');
                    self.out.push_str(m);
                }
                if let Some(r) = region {
                    self.out.push_str(" @");
                    self.out.push_str(r);
                }
            }
            TypeKind::Array { elem, len } => {
                self.out.push('[');
                self.fmt_type(elem);
                self.out.push_str("; ");
                self.fmt_expr(len);
                self.out.push(']');
            }
            TypeKind::Tuple(elems) => {
                self.out.push('(');
                for (i, e) in elems.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    self.fmt_type(e);
                }
                self.out.push(')');
            }
            TypeKind::Dyn(path) => {
                self.out.push_str("dyn ");
                self.out.push_str(&path.display_str());
            }
            TypeKind::Fn {
                params,
                ret,
                effects,
            } => {
                self.out.push_str("fn(");
                for (i, p) in params.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    self.fmt_type(p);
                }
                self.out.push(')');
                if let Some(r) = ret {
                    self.out.push_str(" -> ");
                    self.fmt_type(r);
                }
                if !effects.is_empty() {
                    self.out.push_str(" ! ");
                    self.fmt_effects(effects);
                }
            }
        }
    }

    fn fmt_block(&mut self, blk: &Block) {
        self.out.push_str("{\n");
        self.indent += 1;
        let keep_semi = blk.tail.is_none();
        for (i, st) in blk.stmts.iter().enumerate() {
            self.fmt_stmt(st);
            // A final expression statement without a tail needs its `;`, or
            // re-parsing would turn it into the block's value.
            if keep_semi && i + 1 == blk.stmts.len() && matches!(st.kind, StmtKind::Expr(_)) {
                debug_assert!(self.out.ends_with('\n'));
                self.out.pop();
                self.out.push_str(";\n");
            }
        }
        if let Some(tail) = &blk.tail {
            self.write_indent();
            self.fmt_expr(tail);
            self.out.push('\n');
        }
        self.indent -= 1;
        self.write_indent();
        self.out.push('}');
    }

    fn fmt_stmt(&mut self, st: &Stmt) {
        self.fmt_comments(&st.comments);
        self.write_indent();
        match &st.kind {
            StmtKind::Let {
                is_mut,
                pattern,
                ty,
                value,
            } => {
                self.out.push_str("let ");
                if *is_mut {
                    self.out.push_str("mut ");
                }
                self.fmt_pattern(pattern);
                if let Some(t) = ty {
                    self.out.push_str(": ");
                    self.fmt_type(t);
                }
                self.out.push_str(" = ");
                self.fmt_expr(value);
            }
            StmtKind::Pool { name, value } => {
                self.out.push_str("pool ");
                self.out.push_str(name);
                self.out.push_str(" = ");
                self.fmt_expr(value);
            }
            StmtKind::Assign { target, op, value } => {
                self.fmt_expr(target);
                self.out.push_str(match op {
                    AssignOp::Eq => " = ",
                    AssignOp::PlusEq => " += ",
                    AssignOp::MinusEq => " -= ",
                    AssignOp::StarEq => " *= ",
                    AssignOp::SlashEq => " /= ",
                });
                self.fmt_expr(value);
            }
            StmtKind::Expr(e) => self.fmt_expr(e),
        }
        self.out.push('\n');
    }

    fn fmt_pattern(&mut self, pat: &Pattern) {
        match pat {
            Pattern::Ident(s, _) => self.out.push_str(s),
            Pattern::MutIdent(s, _) => {
                self.out.push_str("mut ");
                self.out.push_str(s);
            }
            Pattern::Wildcard(_) => self.out.push('_'),
            Pattern::IntLit(v, _) => self.out.push_str(v),
            Pattern::BoolLit(b, _) => self.out.push_str(if *b { "true" } else { "false" }),
            Pattern::Tuple(ps, _) => {
                self.out.push('(');
                for (i, p) in ps.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    self.fmt_pattern(p);
                }
                self.out.push(')');
            }
            Pattern::Variant { path, args, .. } => {
                self.out.push_str(&path.display_str());
                if !args.is_empty() {
                    self.out.push('(');
                    for (i, a) in args.iter().enumerate() {
                        if i > 0 {
                            self.out.push_str(", ");
                        }
                        self.fmt_pattern(a);
                    }
                    self.out.push(')');
                }
            }
        }
    }

    fn fmt_expr(&mut self, e: &Expr) {
        match &e.kind {
            ExprKind::IntLit(v) | ExprKind::FloatLit(v) | ExprKind::Ident(v) => {
                self.out.push_str(v)
            }
            ExprKind::StringLit(v) => {
                let written = self
                    .source
                    .and_then(|src| src.get(e.span.start..e.span.end))
                    .filter(|s| s.starts_with('"') && has_code_point_escape(s));
                if let Some(literal) = written {
                    self.out.push_str(literal);
                    return;
                }
                self.out.push('"');
                for ch in v.chars() {
                    match ch {
                        '\n' => self.out.push_str("\\n"),
                        '\r' => self.out.push_str("\\r"),
                        '\t' => self.out.push_str("\\t"),
                        '\\' => self.out.push_str("\\\\"),
                        '"' => self.out.push_str("\\\""),
                        other => self.out.push(other),
                    }
                }
                self.out.push('"');
            }
            ExprKind::BoolLit(b) => self.out.push_str(if *b { "true" } else { "false" }),
            ExprKind::Path(p) => self.out.push_str(&p.display_str()),
            ExprKind::SelfRef => self.out.push_str("self"),
            ExprKind::Grouped(inner) => {
                self.out.push('(');
                self.fmt_expr(inner);
                self.out.push(')');
            }
            ExprKind::Tuple(elems) => {
                self.out.push('(');
                for (i, el) in elems.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    self.fmt_expr(el);
                }
                self.out.push(')');
            }
            ExprKind::ArrayLit(elems) => {
                self.out.push('[');
                for (i, el) in elems.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    self.fmt_expr(el);
                }
                self.out.push(']');
            }
            ExprKind::StructLit { path, fields } => {
                self.out.push_str(&path.display_str());
                self.out.push_str(" { ");
                for (i, f) in fields.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    self.out.push_str(&f.name);
                    self.out.push_str(": ");
                    self.fmt_expr(&f.value);
                }
                self.out.push_str(" }");
            }
            ExprKind::Block(b) => self.fmt_block(b),
            ExprKind::If {
                cond,
                then_branch,
                else_branch,
            } => {
                self.out.push_str("if ");
                self.fmt_expr(cond);
                self.out.push(' ');
                self.fmt_block(then_branch);
                if let Some(el) = else_branch {
                    self.out.push_str(" else ");
                    self.fmt_expr(el);
                }
            }
            ExprKind::Match { scrutinee, arms } => {
                self.out.push_str("match ");
                self.fmt_expr(scrutinee);
                self.out.push_str(" {\n");
                self.indent += 1;
                for arm in arms {
                    self.write_indent();
                    self.fmt_pattern(&arm.pattern);
                    self.out.push_str(" => ");
                    self.fmt_expr(&arm.body);
                    self.out.push_str(",\n");
                }
                self.indent -= 1;
                self.write_indent();
                self.out.push('}');
            }
            ExprKind::For {
                var,
                iter,
                contracts,
                body,
            } => {
                self.out.push_str("for ");
                self.out.push_str(var);
                self.out.push_str(" in ");
                self.fmt_expr(iter);
                for c in contracts {
                    self.out.push('\n');
                    self.write_indent();
                    self.out.push_str("  ");
                    self.fmt_contract(c);
                }
                if contracts.is_empty() {
                    self.out.push(' ');
                } else {
                    self.out.push('\n');
                    self.write_indent();
                }
                self.fmt_block(body);
            }
            ExprKind::While {
                cond,
                contracts,
                body,
            } => {
                self.out.push_str("while ");
                self.fmt_expr(cond);
                for c in contracts {
                    self.out.push('\n');
                    self.write_indent();
                    self.out.push_str("  ");
                    self.fmt_contract(c);
                }
                if contracts.is_empty() {
                    self.out.push(' ');
                } else {
                    self.out.push('\n');
                    self.write_indent();
                }
                self.fmt_block(body);
            }
            ExprKind::AsyncScope {
                pool_expr,
                scope_var,
                body,
            } => {
                self.out.push_str("async scope(");
                self.fmt_mode(pool_expr.mode);
                self.fmt_expr(&pool_expr.expr);
                self.out.push_str(") |");
                self.out.push_str(scope_var);
                self.out.push_str("| ");
                self.fmt_block(body);
            }
            ExprKind::Closure { params, body } => {
                self.out.push('|');
                for (i, p) in params.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    self.out.push_str(p);
                }
                self.out.push_str("| ");
                self.fmt_expr(body);
            }
            ExprKind::Return(val) => {
                self.out.push_str("return");
                if let Some(v) = val {
                    self.out.push(' ');
                    self.fmt_expr(v);
                }
            }
            ExprKind::Break => self.out.push_str("break"),
            ExprKind::Continue => self.out.push_str("continue"),
            ExprKind::Old(inner) => {
                self.out.push_str("old(");
                self.fmt_expr(inner);
                self.out.push(')');
            }
            ExprKind::Quant {
                kind,
                var,
                domain,
                body,
            } => {
                self.out.push_str(match kind {
                    QuantKind::Forall => "forall ",
                    QuantKind::Exists => "exists ",
                });
                self.out.push_str(var);
                self.out.push_str(" in ");
                self.fmt_expr(domain);
                self.out.push_str(" => ");
                self.fmt_expr(body);
            }
            ExprKind::Unary { op, expr } => {
                self.out.push_str(match op {
                    UnaryOp::Neg => "-",
                    UnaryOp::Not => "!",
                    UnaryOp::BitNot => "~",
                });
                self.fmt_expr(expr);
            }
            ExprKind::Binary { op, lhs, rhs } => {
                self.fmt_expr(lhs);
                self.out.push_str(match op {
                    BinOp::Or => " || ",
                    BinOp::And => " && ",
                    BinOp::Eq => " == ",
                    BinOp::Ne => " != ",
                    BinOp::Lt => " < ",
                    BinOp::Le => " <= ",
                    BinOp::Gt => " > ",
                    BinOp::Ge => " >= ",
                    BinOp::Range => "..",
                    BinOp::BitOr => " | ",
                    BinOp::BitXor => " ^ ",
                    BinOp::BitAnd => " & ",
                    BinOp::Add => " + ",
                    BinOp::Sub => " - ",
                    BinOp::Mul => " * ",
                    BinOp::Div => " / ",
                    BinOp::Rem => " % ",
                    BinOp::Shl => " << ",
                    BinOp::Shr => " >> ",
                    BinOp::AddWrap => " +% ",
                    BinOp::SubWrap => " -% ",
                    BinOp::MulWrap => " *% ",
                    BinOp::AddSat => " +| ",
                    BinOp::SubSat => " -| ",
                    BinOp::MulSat => " *| ",
                    BinOp::AddChk => " +? ",
                    BinOp::SubChk => " -? ",
                    BinOp::MulChk => " *? ",
                });
                self.fmt_expr(rhs);
            }
            ExprKind::Cast { expr, ty } => {
                self.fmt_expr(expr);
                self.out.push_str(" as ");
                self.fmt_type(ty);
            }
            ExprKind::Call { callee, args } => {
                self.fmt_expr(callee);
                self.out.push('(');
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    self.fmt_mode(a.mode);
                    self.fmt_expr(&a.expr);
                }
                self.out.push(')');
            }
            ExprKind::Field { target, name } => {
                self.fmt_expr(target);
                self.out.push('.');
                self.out.push_str(name);
            }
            ExprKind::Bracket { target, items } => {
                self.fmt_expr(target);
                self.out.push('[');
                for (i, it) in items.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    match it {
                        BracketItem::Type(t) => self.fmt_type(t),
                        BracketItem::Effect(e) => {
                            self.out.push('!');
                            self.out.push_str(&e.name);
                        }
                        BracketItem::Expr(ex) => self.fmt_expr(ex),
                    }
                }
                self.out.push(']');
            }
            ExprKind::Await(inner) => {
                self.fmt_expr(inner);
                self.out.push_str(".await");
            }
            ExprKind::Try(inner) => {
                self.fmt_expr(inner);
                self.out.push('?');
            }
        }
    }
}
