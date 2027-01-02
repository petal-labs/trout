//! Trout v0.1 Abstract Syntax Tree covering Spec §2.3 EBNF.

use crate::span::Span;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceFile {
    /// Original file and owning module for visibility checks after binding.
    pub origin: Option<ModuleSource>,
    /// Identifiers with no lexical value binding, for diagnostics on unqualified statics.
    pub unbound_values: Option<std::collections::BTreeSet<usize>>,
    /// Identifiers that the binder resolved to a parameter or local variable, by position.
    pub local_values: std::collections::BTreeSet<usize>,
    /// External names read by lockable declarations during binding, indexed by item start.
    pub lock_reads: std::collections::BTreeMap<usize, Vec<LockRead>>,
    /// Set by the toolchain module resolver after parsing.
    pub std_module: Option<String>,
    /// The resolver matched this module against the compiler-bundled source bytes.
    pub bundled_std: bool,
    /// Set by the package/workspace resolver for files belonging to a named package.
    pub package_id: Option<String>,
    pub imports: Vec<Import>,
    pub items: Vec<TopItem>,
    pub trailing_comments: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleSource {
    pub module: String,
    pub file: std::path::PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum LockRead {
    Type(String),
    Value(String),
}

impl SourceFile {
    /// Module edges for discovery, including imports local to specs and implementations.
    pub fn module_imports(&self) -> impl Iterator<Item = &Import> {
        self.imports.iter().chain(
            self.items
                .iter()
                .flat_map(|item| item.kind.scoped_imports()),
        )
    }
}

impl TopItemKind {
    pub fn scoped_imports(&self) -> impl Iterator<Item = &Import> {
        let (spec, implementation) = match self {
            Self::Spec(d) => (d.members.as_slice(), &[][..]),
            Self::Impl(d) => (&[][..], d.members.as_slice()),
            _ => (&[][..], &[][..]),
        };
        spec.iter()
            .filter_map(|m| m.kind.as_import())
            .chain(implementation.iter().filter_map(|m| m.kind.as_import()))
    }
}

impl SpecDecl {
    pub fn imports(&self) -> impl Iterator<Item = &Import> {
        self.members.iter().filter_map(|m| match &m.kind {
            SpecMemberKind::Import(i) => Some(i),
            _ => None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Path {
    pub segments: Vec<PathSegment>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathSegment {
    pub name: String,
    pub sep: PathSep,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathSep {
    None,
    Dot,
    ColonColon,
}

impl Path {
    pub fn display_str(&self) -> String {
        let mut out = String::new();
        for seg in &self.segments {
            match seg.sep {
                PathSep::None => {}
                PathSep::Dot => out.push('.'),
                PathSep::ColonColon => out.push_str("::"),
            }
            out.push_str(&seg.name);
        }
        out
    }

    /// Complete lookup key for a type or spec owner after import binding. Specs
    /// can declare dotted paths, while call sites use namespace separators.
    pub fn owner_key(&self) -> std::borrow::Cow<'_, str> {
        if let [segment] = self.segments.as_slice() {
            return std::borrow::Cow::Borrowed(&segment.name);
        }
        let mut key = String::new();
        for (i, segment) in self.segments.iter().enumerate() {
            if i != 0 {
                key.push_str("::");
            }
            key.push_str(&segment.name);
        }
        key.into()
    }

    pub fn last_ident(&self) -> &str {
        self.segments.last().map(|s| s.name.as_str()).unwrap_or("")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedImport {
    pub module: String,
    /// Original declaration name, or None for a module import.
    pub member: Option<String>,
}

/// Syntax shared by the explicit bindings expanded from a single import group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportGroup {
    pub prefix: Path,
    pub span: Span,
    pub comments: Vec<String>,
    pub trailing_comments: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Import {
    pub group: Option<std::sync::Arc<ImportGroup>>,
    /// A file-level public path to the original module or declaration.
    pub reexport: bool,
    pub resolved: Option<Box<ResolvedImport>>,
    pub comments: Vec<String>,
    pub path: Path,
    pub alias: Option<String>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attr {
    pub name: String,
    pub args: Vec<Expr>,
    pub span: Span,
}

/// Source-level access, ordered from narrowest to widest.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Visibility {
    #[default]
    Module,
    Package,
    Public,
}

impl Visibility {
    pub fn is_public(self) -> bool {
        self == Self::Public
    }

    pub fn prefix(self) -> &'static str {
        match self {
            Self::Module => "",
            Self::Package => "pub(package) ",
            Self::Public => "pub ",
        }
    }

    pub fn accessible_from(self, owner: &str, from: &str) -> bool {
        owner == from
            || self.is_public()
            || (self == Self::Package && owner.split("::").next() == from.split("::").next())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopItem {
    pub comments: Vec<String>,
    pub attrs: Vec<Attr>,
    pub visibility: Visibility,
    pub kind: TopItemKind,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TopItemKind {
    Spec(SpecDecl),
    Impl(ImplDecl),
    Fn(FnDecl),
    GhostFn(FnDecl),
    Struct(StructDecl),
    Enum(EnumDecl),
    TypeAlias(TypeAliasDecl),
    Const(ConstDecl),
    ExternBlock(ExternBlock),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpecDecl {
    /// Ghost references selected by the module binder, keyed by original source span.
    pub resolved_ghosts: Vec<(Span, String)>,
    pub path: Path,
    pub generics: Vec<GenericParam>,
    pub bounds: Vec<Path>,
    pub members: Vec<SpecMember>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpecMember {
    pub comments: Vec<String>,
    pub attrs: Vec<Attr>,
    pub visibility: Visibility,
    pub kind: SpecMemberKind,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpecMemberKind {
    Import(Import),
    FnSig(FnSig),
    GhostFn(FnDecl),
    Struct(StructDecl),
    Enum(EnumDecl),
    TypeAlias(TypeAliasDecl),
    Const(ConstDecl),
}

impl SpecMemberKind {
    pub fn as_import(&self) -> Option<&Import> {
        if let Self::Import(i) = self {
            Some(i)
        } else {
            None
        }
    }
}

impl SpecMember {
    pub fn name(&self) -> Option<&str> {
        Some(match &self.kind {
            SpecMemberKind::Import(_) => return None,
            SpecMemberKind::FnSig(f) => &f.name,
            SpecMemberKind::GhostFn(f) => &f.sig.name,
            SpecMemberKind::Struct(s) => &s.name,
            SpecMemberKind::Enum(e) => &e.name,
            SpecMemberKind::TypeAlias(t) => &t.name,
            SpecMemberKind::Const(c) => &c.name,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImplDecl {
    pub generics: Vec<GenericParam>,
    pub path: Path,
    pub path_args: Vec<TypeArg>,
    pub for_type: Option<TypeExpr>,
    pub members: Vec<ImplMember>,
}

impl ImplDecl {
    /// The named owner of a receiver method, including every path segment.
    pub fn receiver_path(&self) -> Option<&Path> {
        match &self.for_type {
            None => Some(&self.path),
            Some(TypeExpr {
                kind: TypeKind::Named { path, .. },
                ..
            }) => Some(path),
            _ => None,
        }
    }

    /// A dotted inherent spec such as `finance.Budget` describes methods on
    /// the concrete `Budget`. An explicit `for` type or a namespace-qualified
    /// type owns its methods under the complete name.
    pub fn receiver_key(&self) -> Option<std::borrow::Cow<'_, str>> {
        let path = self.receiver_path()?;
        if self.for_type.is_none() && path.segments.last()?.sep == PathSep::Dot {
            Some(path.last_ident().into())
        } else {
            Some(path.owner_key())
        }
    }

    /// The type of `self` in both inherent and spec implementations.
    pub fn receiver_type(&self) -> TypeExpr {
        self.for_type.clone().unwrap_or_else(|| TypeExpr {
            kind: TypeKind::Named {
                path: if self
                    .path
                    .segments
                    .last()
                    .is_some_and(|s| s.sep == PathSep::Dot)
                {
                    Path {
                        segments: vec![PathSegment {
                            name: self.path.last_ident().into(),
                            sep: PathSep::None,
                        }],
                        span: self.path.span,
                    }
                } else {
                    self.path.clone()
                },
                args: self.path_args.clone(),
                member: None,
                region: None,
            },
            span: self.path.span,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImplMember {
    pub comments: Vec<String>,
    pub attrs: Vec<Attr>,
    pub visibility: Visibility,
    pub kind: ImplMemberKind,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImplMemberKind {
    Import(Import),
    Fn(FnDecl),
    GhostFn(FnDecl),
    Const(ConstDecl),
}

impl ImplMemberKind {
    pub fn as_import(&self) -> Option<&Import> {
        if let Self::Import(i) = self {
            Some(i)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternBlock {
    /// Explicit function visibility, keyed by signature start across linkage rewrites.
    pub visibility: std::collections::BTreeMap<usize, Visibility>,
    /// Fixed C names for declarations whose Trout linkage is module-qualified.
    pub link_names: std::collections::BTreeMap<String, String>,
    pub abi: String,
    pub fns: Vec<FnSig>,
    /// `@link_name("c_symbol")` of each function in `fns`, by position.
    pub link_attrs: Vec<Option<String>>,
    /// Whether each function in `fns` carries `@blocking` (offloaded to the blocking pool from
    /// async frames), by position.
    pub blocking_attrs: Vec<bool>,
}

impl ExternBlock {
    /// Whether the function at `index` is declared `@blocking`.
    pub fn is_blocking(&self, index: usize) -> bool {
        self.blocking_attrs.get(index).copied().unwrap_or(false)
    }
    /// Each function with the C symbol it binds: its `@link_name`, else its own name.
    pub fn bindings(&self) -> impl Iterator<Item = (&FnSig, &str)> {
        self.fns.iter().enumerate().map(|(i, sig)| {
            let symbol = self
                .link_names
                .get(&sig.name)
                .map(String::as_str)
                .or_else(|| self.link_attrs.get(i).and_then(Option::as_deref));
            (sig, symbol.unwrap_or(&sig.name))
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenericParam {
    pub is_effect: bool,
    pub name: String,
    pub bounds: Vec<Path>,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ParamMode {
    In,
    Mut,
    Move,
}

impl ParamMode {
    /// The keyword in front of a parameter or argument, with a space after it.
    pub fn prefix(self) -> &'static str {
        match self {
            ParamMode::In => "",
            ParamMode::Mut => "mut ",
            ParamMode::Move => "move ",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParamType {
    Type(TypeExpr),
    StackPool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Param {
    Receiver {
        mode: ParamMode,
        span: Span,
    },
    Named {
        mode: ParamMode,
        name: String,
        ty: ParamType,
        span: Span,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectSpec {
    pub name: String,
    pub arg: Option<String>,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContractKind {
    Req,
    Ens,
    Inv,
    Dec,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractClause {
    pub kind: ContractKind,
    pub expr: Expr,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FnSig {
    pub name: String,
    /// All generics in scope, with parameters declared by this function first.
    /// Consumers of standalone signatures (including verification) need the
    /// enclosing impl's parameters even when the method declares none.
    pub generics: Vec<GenericParam>,
    pub inherited_generics: usize,
    pub params: Vec<Param>,
    pub ret_type: Option<TypeExpr>,
    pub effects: Vec<EffectSpec>,
    pub contracts: Vec<ContractClause>,
    pub span: Span,
}

impl FnSig {
    pub fn declared_generics(&self) -> &[GenericParam] {
        &self.generics[..self.generics.len() - self.inherited_generics]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FnDecl {
    pub sig: FnSig,
    pub body: Block,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructDecl {
    pub name: String,
    pub generics: Vec<GenericParam>,
    pub region: Option<String>,
    pub fields: Vec<FieldDecl>,
    pub invariants: Vec<ContractClause>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldDecl {
    pub visibility: Visibility,
    pub name: String,
    pub ty: TypeExpr,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumDecl {
    pub name: String,
    pub generics: Vec<GenericParam>,
    pub region: Option<String>,
    pub variants: Vec<VariantDecl>,
}

pub fn builtin_variant_owner(variant: &str) -> Option<&'static str> {
    match variant {
        "Some" | "None" => Some("Option"),
        "Ok" | "Err" => Some("Result"),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VariantDecl {
    /// The binder resolved this constructor under a local enum shadowing a built-in enum.
    pub shadows_builtin: bool,
    pub name: String,
    pub fields: Vec<TypeExpr>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeAliasDecl {
    pub name: String,
    pub generics: Vec<GenericParam>,
    pub target: Option<TypeExpr>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConstDecl {
    pub name: String,
    pub ty: TypeExpr,
    pub value: Expr,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeExpr {
    pub kind: TypeKind,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeKind {
    Named {
        path: Path,
        args: Vec<TypeArg>,
        member: Option<String>,
        region: Option<String>,
    },
    Array {
        elem: Box<TypeExpr>,
        len: Box<Expr>,
    },
    Tuple(Vec<TypeExpr>),
    Dyn(Path),
    Fn {
        params: Vec<TypeExpr>,
        /// How each parameter is passed.
        modes: Vec<ParamMode>,
        ret: Option<Box<TypeExpr>>,
        effects: Vec<EffectSpec>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeArg {
    Type(TypeExpr),
    Effect(EffectSpec),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub stmts: Vec<Stmt>,
    pub tail: Option<Box<Expr>>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stmt {
    pub comments: Vec<String>,
    pub kind: StmtKind,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StmtKind {
    Let {
        is_mut: bool,
        pattern: Pattern,
        ty: Option<TypeExpr>,
        value: Expr,
    },
    Pool {
        name: String,
        value: Expr,
    },
    Assign {
        target: Expr,
        op: AssignOp,
        value: Expr,
    },
    Expr(Expr),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssignOp {
    Eq,
    PlusEq,
    MinusEq,
    StarEq,
    SlashEq,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pattern {
    Ident(String, Span),
    MutIdent(String, Span),
    Wildcard(Span),
    IntLit(String, Span),
    BoolLit(bool, Span),
    Tuple(Vec<Pattern>, Span),
    Variant {
        path: Path,
        args: Vec<Pattern>,
        span: Span,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallArg {
    pub mode: ParamMode,
    pub expr: Expr,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BracketItem {
    Type(TypeExpr),
    Effect(EffectSpec),
    Expr(Expr),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchArm {
    pub pattern: Pattern,
    pub body: Expr,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructLitField {
    pub name: String,
    pub value: Expr,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuantKind {
    Forall,
    Exists,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Neg,
    Not,
    BitNot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Or,
    And,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Range,
    BitOr,
    BitXor,
    BitAnd,
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Shl,
    Shr,
    AddWrap,
    SubWrap,
    MulWrap,
    AddSat,
    SubSat,
    MulSat,
    AddChk,
    SubChk,
    MulChk,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expr {
    pub kind: ExprKind,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExprKind {
    IntLit(String),
    FloatLit(String),
    StringLit(String),
    BoolLit(bool),
    Ident(String),
    Path(Path),
    SelfRef,
    Grouped(Box<Expr>),
    Tuple(Vec<Expr>),
    ArrayLit(Vec<Expr>),
    StructLit {
        path: Path,
        fields: Vec<StructLitField>,
    },
    Block(Block),
    If {
        cond: Box<Expr>,
        then_branch: Block,
        else_branch: Option<Box<Expr>>,
    },
    Match {
        scrutinee: Box<Expr>,
        arms: Vec<MatchArm>,
    },
    For {
        var: String,
        iter: Box<Expr>,
        contracts: Vec<ContractClause>,
        body: Block,
    },
    While {
        cond: Box<Expr>,
        contracts: Vec<ContractClause>,
        body: Block,
    },
    AsyncScope {
        pool_expr: Box<CallArg>,
        scope_var: String,
        body: Block,
    },
    Closure {
        params: Vec<String>,
        /// How each parameter is passed.
        modes: Vec<ParamMode>,
        body: Box<Expr>,
    },
    Return(Option<Box<Expr>>),
    Break,
    Continue,
    Old(Box<Expr>),
    Quant {
        kind: QuantKind,
        var: String,
        domain: Box<Expr>,
        body: Box<Expr>,
    },
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    Binary {
        op: BinOp,
        lhs: Box<Expr>,
        rhs: Box<Expr>,
    },
    Cast {
        expr: Box<Expr>,
        ty: TypeExpr,
    },
    Call {
        callee: Box<Expr>,
        args: Vec<CallArg>,
    },
    Field {
        target: Box<Expr>,
        name: String,
    },
    Bracket {
        target: Box<Expr>,
        items: Vec<BracketItem>,
    },
    Await(Box<Expr>),
    Try(Box<Expr>),
}
