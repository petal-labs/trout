//! General AST-to-MIR Lowering (`trout-mir::lower`):
//!
//! Compiles arbitrary synchronous Trout functions into flat, zero-GC `MirModule` IR:
//! - Primitive scalars (`i8`..`i64`, `u8`..`u64`, `usize`, `bool`, strict IEEE-754 `f64`)
//! - User-defined `struct`s (including generic structs) flattened to stack-slot word layouts
//! - User-defined `enum`s, built-in `Option[T]`, and `Result[T, E]` (tagged stack-slot layouts)
//! - `match` expressions (variants, literals, wildcards, bindings) and postfix `?` early-return
//! - `if`/`else if`/`else`, `while`, `for i in a..b`, `break`, `continue`, `return`, `&&`/`||`
//! - Checked (`+?`/`-?`/`*?`), saturating (`+|`/`-|`/`*|`), and wrapping (`+%`/`-%`/`*%`) arithmetic
//! - Multi-function call graphs, `mut` aggregate parameters (MVS exclusive pointers), recursion
//! - On-demand static monomorphization of generic functions (`fn f[T](...)`)

mod bytes;
mod channels;
mod closures;
mod exhaustive;
mod memory;
mod numeric;
mod pools;
mod regions;
mod scope;
mod task_group;
mod threads;
use closures::Closure;
mod standard;
mod standard_build;
mod standard_io;
pub use pools::PoolKind;
use regions::Regions;

use crate::{CAbiSig, CAbiTy, Tests};
use crate::{
    LowerError, MirBinOp, MirBitUnOp, MirBlock, MirCmp, MirExternFn, MirFn, MirOperand, MirParam,
    MirStmt, MirTerminator, MirType, NoAliasJustification,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use trout_check::callable_keys::{CallableNames, Resolution};
use trout_check::checker::source_name;
use trout_check::checker::{cannot_infer, explicit_bindings, infer_type_arguments};
use trout_syntax::ast::*;
use trout_syntax::span::Span;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum IntKind {
    I8,
    I16,
    I32,
    I64,
    Isize,
    U8,
    U16,
    U32,
    U64,
    Usize,
    Bool,
}

impl IntKind {
    pub fn bounds(self) -> (i64, i64) {
        match self {
            Self::I8 => (i8::MIN as i64, i8::MAX as i64),
            Self::I16 => (i16::MIN as i64, i16::MAX as i64),
            Self::I32 => (i32::MIN as i64, i32::MAX as i64),
            Self::I64 | Self::Isize | Self::U64 | Self::Usize => (i64::MIN, i64::MAX),
            Self::U8 => (0, u8::MAX as i64),
            Self::U16 => (0, u16::MAX as i64),
            Self::U32 => (0, u32::MAX as i64),
            Self::Bool => (0, 1),
        }
    }

    pub fn wrap_mask(self) -> Option<i64> {
        match self {
            Self::U8 => Some(0xFF),
            Self::U16 => Some(0xFFFF),
            Self::U32 => Some(0xFFFF_FFFF),
            _ => None,
        }
    }

    pub fn bit_width(self) -> u32 {
        match self {
            Self::I8 | Self::U8 => 8,
            Self::I16 | Self::U16 => 16,
            Self::I32 | Self::U32 => 32,
            Self::I64 | Self::Isize | Self::U64 | Self::Usize => 64,
            Self::Bool => 1,
        }
    }

    pub fn is_signed(self) -> bool {
        matches!(
            self,
            Self::I8 | Self::I16 | Self::I32 | Self::I64 | Self::Isize
        )
    }

    pub fn width_mask(self) -> Option<i64> {
        match self {
            Self::I8 | Self::U8 => Some(0xFF),
            Self::I16 | Self::U16 => Some(0xFFFF),
            Self::I32 | Self::U32 => Some(0xFFFF_FFFF),
            _ => None,
        }
    }

    pub fn mangle(self) -> &'static str {
        match self {
            Self::I8 => "i8",
            Self::I16 => "i16",
            Self::I32 => "i32",
            Self::I64 => "i64",
            Self::Isize => "isize",
            Self::U8 => "u8",
            Self::U16 => "u16",
            Self::U32 => "u32",
            Self::U64 => "u64",
            Self::Usize => "usize",
            Self::Bool => "bool",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ResolvedTy {
    Unit,
    Int(IntKind),
    I128,
    U128,
    F32,
    F64,
    StrLit,
    Str,
    Bytes,
    StackPool,
    TaskPool,
    Pool {
        kind: PoolKind,
        elem: Box<ResolvedTy>,
        typed: bool,
    },
    PoolKey(PoolKind, Box<ResolvedTy>),
    Span(Box<ResolvedTy>),
    Chunk,
    DynSpec(String),
    FnClosure,
    Slice(Box<ResolvedTy>),
    Struct {
        name: String,
        type_args: Vec<ResolvedTy>,
    },
    Enum {
        name: String,
        type_args: Vec<ResolvedTy>,
    },
    Tuple(Vec<ResolvedTy>),
}

/// The type as source spells it.
impl std::fmt::Display for ResolvedTy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let list = |items: &[Self]| {
            let items: Vec<_> = items.iter().map(Self::to_string).collect();
            items.join(", ")
        };
        let named = |name: &str, args: &[Self]| {
            let name = source_name(name);
            match args {
                [] => name,
                _ => format!("{name}[{}]", list(args)),
            }
        };
        f.write_str(&match self {
            Self::Unit => "()".into(),
            Self::StackPool => "@stack".into(),
            Self::TaskPool => "TaskPool".into(),
            Self::Pool { kind, elem, .. } => format!("{kind:?}Pool[{elem}]"),
            Self::PoolKey(kind, elem) => format!("{kind:?}Id[{elem}]"),
            Self::Span(elem) => format!("Span[{elem}]"),
            Self::Chunk => "Chunk".into(),
            Self::DynSpec(spec) => format!("dyn {}", named(spec, &[])),
            Self::FnClosure => "fn".into(),
            Self::Slice(elem) => format!("Slice[{elem}]"),
            Self::Struct { name, type_args } | Self::Enum { name, type_args } => {
                named(name, type_args)
            }
            Self::Tuple(items) => format!("({})", list(items)),
            _ => self.type_name().unwrap_or_default().into(),
        })
    }
}

impl ResolvedTy {
    fn type_arguments(&self, constructor: &str) -> Option<&[Self]> {
        match self {
            Self::Struct { name, type_args } | Self::Enum { name, type_args }
                if name == constructor =>
            {
                Some(type_args)
            }
            Self::Tuple(items) if constructor == "()" => Some(items),
            Self::Slice(elem) if constructor == "Slice" => Some(std::slice::from_ref(elem)),
            Self::Pool { kind, elem, .. } if PoolKind::named(constructor) == Some(*kind) => {
                Some(std::slice::from_ref(elem))
            }
            _ if constructor == "Box" => Some(std::slice::from_ref(self)),
            _ => None,
        }
    }

    pub fn is_aggregate(&self) -> bool {
        matches!(
            self,
            Self::I128
                | Self::U128
                | Self::Struct { .. }
                | Self::Enum { .. }
                | Self::Slice(_)
                | Self::Str
                | Self::Bytes
                | Self::Pool { .. }
                | Self::Span(_)
                | Self::PoolKey(..)
                | Self::Chunk
                | Self::DynSpec(_)
        ) || matches!(self, Self::Tuple(es) if !es.is_empty())
    }

    pub fn is_f32(&self) -> bool {
        matches!(self, Self::F32)
    }

    pub fn is_f64(&self) -> bool {
        matches!(self, Self::F64)
    }

    pub fn is_int128(&self) -> bool {
        matches!(self, Self::I128 | Self::U128)
    }

    pub fn int_kind(&self) -> Option<IntKind> {
        match self {
            Self::Int(k) => Some(*k),
            _ => None,
        }
    }

    pub fn type_name(&self) -> Option<&str> {
        match self {
            Self::Struct { name, .. } | Self::Enum { name, .. } => Some(name.as_str()),
            Self::Int(k) => Some(k.mangle()),
            Self::I128 => Some("i128"),
            Self::U128 => Some("u128"),
            Self::F32 => Some("f32"),
            Self::F64 => Some("f64"),
            Self::Str | Self::StrLit => Some("Str"),
            Self::Bytes => Some("Bytes"),
            _ => None,
        }
    }

    pub fn mangle(&self) -> String {
        match self {
            Self::Unit => "unit".into(),
            Self::Int(k) => k.mangle().into(),
            Self::I128 => "i128".into(),
            Self::U128 => "u128".into(),
            Self::F32 => "f32".into(),
            Self::F64 => "f64".into(),
            Self::StrLit => "strlit".into(),
            Self::Str => "str".into(),
            Self::Bytes => "bytes".into(),
            Self::StackPool => "pool".into(),
            Self::TaskPool => "tasks".into(),
            Self::Pool { kind, elem, typed } => {
                format!("pool.{kind:?}.{}.{}", u8::from(*typed), elem.mangle())
            }
            Self::Span(elem) => format!("span.{}", elem.mangle()),
            Self::PoolKey(kind, elem) => format!("key.{kind:?}.{}", elem.mangle()),
            Self::Chunk => "chunk".into(),
            Self::DynSpec(s) => format!("dyn.{}", symbol_part(s)),
            Self::FnClosure => "fn".into(),
            Self::Slice(elem) => format!("slice.{}", elem.mangle()),
            Self::Struct { name, type_args } => {
                format!("struct.{}.{}", symbol_part(name), type_list(type_args))
            }
            Self::Enum { name, type_args } => {
                format!("enum.{}.{}", symbol_part(name), type_list(type_args))
            }
            Self::Tuple(items) => format!("tuple.{}", type_list(items)),
        }
    }

    pub fn scalar_mir_type(&self) -> MirType {
        match self {
            Self::Unit | Self::StrLit | Self::FnClosure => MirType::Unit,
            Self::TaskPool | Self::Int(_) => MirType::I64,
            Self::F32 => MirType::F32,
            Self::F64 => MirType::F64,
            Self::StackPool => MirType::PoolPtr,
            Self::I128
            | Self::U128
            | Self::Str
            | Self::Bytes
            | Self::Pool { .. }
            | Self::Span(_)
            | Self::PoolKey(..)
            | Self::Chunk
            | Self::DynSpec(_)
            | Self::Slice(_)
            | Self::Struct { .. }
            | Self::Enum { .. }
            | Self::Tuple(_) => MirType::PtrI64,
        }
    }
}

// Lengths frame components even when names or nested types contain separators.
fn symbol_part(name: &str) -> String {
    format!("{}x{name}", name.len())
}

fn type_list(types: &[ResolvedTy]) -> String {
    types.iter().map(|ty| symbol_part(&ty.mangle())).collect()
}

#[derive(Debug, Clone)]
struct FnTemplate {
    qname: String,
    decl: FnDecl,
    proven: bool,
    /// `@unverified`: its `req`/`ens` clauses are checked at run time.
    unverified: bool,
    receiver_type: Option<TypeExpr>,
    /// The type an impl function without a receiver belongs to.
    owner_type: Option<TypeExpr>,
    channel_library: bool,
    /// Position of the declaring file in the lowered workspace, for error locations.
    file: usize,
    /// Declared in a std file: its bare variant names never resolve to user enums.
    std_code: bool,
    /// Root-file `pub fn` or an included test: eligible for external linkage.
    exported: bool,
}

#[derive(Debug, Clone)]
struct MonoInstanceKey {
    fn_name: String,
    type_args: Vec<ResolvedTy>,
    closure_bindings: BTreeMap<String, Closure>,
    closure_tag: Option<usize>,
}

impl MonoInstanceKey {
    fn export_name(&self) -> String {
        if self.type_args.is_empty() && self.closure_tag.is_none() {
            return format!("trout_{}", self.fn_name);
        }
        // A dot cannot occur in a source identifier. A specialization cannot
        // alias an ordinary function, even one named e.g. echo__i64.
        let mut base = format!(
            "trout_mono.{}.{}",
            symbol_part(&self.fn_name),
            type_list(&self.type_args)
        );
        if let Some(tag) = self.closure_tag {
            base.push_str(&format!(".closure.{tag}"));
        }
        base
    }
}

/// A function-value specialization: callee, type arguments and its bound callbacks, with
/// captures already renamed to `capture.N` so a forwarded callback compares equal.
type ClosureInstanceKey = (String, Vec<ResolvedTy>, BTreeMap<String, Closure>);
/// Interned bindings and their tags for one `(callee, type arguments)` pair.
#[derive(Default)]
struct ClosureInstances {
    entries: Vec<(BTreeMap<String, Closure>, usize)>,
    /// Index into `entries` of each instance requested from within the callee's own
    /// recursion (direct or mutual); only these count toward `MAX_CLOSURE_INSTANCES`.
    recursive: Vec<usize>,
}

struct WorkspaceIndex {
    structs: BTreeMap<String, StructDecl>,
    aliases: BTreeMap<String, TypeAliasDecl>,
    /// How many aliases `resolve_type` is inside, to stop at one that names itself.
    alias_depth: std::cell::Cell<usize>,
    enums: BTreeMap<String, EnumDecl>,
    consts: BTreeMap<String, (TypeExpr, Expr)>,
    specs: BTreeMap<String, Vec<FnSig>>,
    spec_impls: BTreeMap<String, BTreeSet<String>>,
    extern_fns: BTreeMap<String, FnSig>,
    /// Externs a lowered call references; only these get a C import and wrapper.
    used_externs: BTreeSet<String>,
    /// `@blocking` externs, each of which also gets an exported worker adapter.
    blocking_externs: BTreeSet<String>,
    /// C symbol (`@link_name`, else the Trout name) of each extern, by Trout name.
    extern_symbols: BTreeMap<String, String>,
    fns: BTreeMap<String, FnTemplate>,
    qualified_fns: BTreeMap<String, String>,
    /// Bare-name and partial-path resolution, shared with the checker and the verifier.
    names: CallableNames,
    methods: BTreeMap<(String, String), String>,
    /// Every enum that declares each variant name. A bare variant resolves from the expected
    /// type when several enums share the name; `trout check` reports the rest as E0180.
    /// Each entry also records whether the enum is declared in a std file.
    variant_to_enum: BTreeMap<String, Vec<(String, bool)>>,
    mono_queue: VecDeque<MonoInstanceKey>,
    mono_seen: BTreeSet<String>,
    /// Tags of function-value specializations, interned by structural key so a forwarded
    /// callback (direct or mutual recursion) reuses its instance instead of minting a new one.
    closure_instances: BTreeMap<(String, Vec<ResolvedTy>), ClosureInstances>,
    /// Functions whose specializations led to each closure tag being requested.
    tag_chains: BTreeMap<usize, BTreeSet<String>>,
    /// The chain of the instance being lowered, including its own function.
    lowering_chain: BTreeSet<String>,
    next_closure_tag: usize,
    runtime_fns: BTreeMap<String, MirExternFn>,
    helper_fns: BTreeMap<String, MirFn>,
    /// View flow of every lowered function, checked once all of them are known.
    tapes: Vec<regions::Tape>,
}

impl WorkspaceIndex {
    fn add_variant(&mut self, variant: &str, enum_name: &str, std_enum: bool) {
        let enums = self.variant_to_enum.entry(variant.to_owned()).or_default();
        if !enums.iter().any(|(e, _)| e == enum_name) {
            enums.push((enum_name.to_owned(), std_enum));
        }
    }

    /// Whether an enum visible from std (`std_code`) or user code declares `variant`.
    fn declares_variant(&self, variant: &str, std_code: bool) -> bool {
        self.variant_to_enum
            .get(variant)
            .is_some_and(|es| es.iter().any(|(_, s)| *s || !std_code))
    }

    /// The enum a bare variant name builds: the expected enum when it declares the variant,
    /// else the only enum that does. `None` when no enum declares it. Without a deciding
    /// expected type, std code (`std_code`) sees only built-in and std enums, so a user enum
    /// never makes std ambiguous. Several candidates with no deciding expected type never
    /// reach lowering: `trout check` reports them as E0180.
    fn variant_enum(
        &self,
        variant: &str,
        expected: Option<&ResolvedTy>,
        std_code: bool,
    ) -> Result<Option<String>, LowerError> {
        let builtin = builtin_variant_owner(variant);
        let declared = self.variant_to_enum.get(variant).map(Vec::as_slice);
        let declared = declared.unwrap_or_default();
        if let Some(ResolvedTy::Enum { name, .. }) = expected
            && (builtin == Some(name.as_str())
                || self
                    .enums
                    .get(name)
                    .is_some_and(|e| e.variants.iter().any(|v| v.name == variant)))
        {
            return Ok(Some(name.clone()));
        }
        let mut candidates: Vec<&str> = builtin.into_iter().collect();
        candidates.extend(
            declared
                .iter()
                .filter(|(e, std_enum)| (*std_enum || !std_code) && builtin != Some(e.as_str()))
                .map(|(e, _)| e.as_str()),
        );
        match candidates.as_slice() {
            [] => Ok(None),
            [only] => Ok(Some((*only).to_owned())),
            _ => Err(err(format!(
                "ambiguous variant `{variant}` reached MIR; trout check should have reported E0180"
            ))),
        }
    }

    fn new(
        files: &[SourceFile],
        proven_symbols: &BTreeMap<String, bool>,
        specialized_exports: &BTreeSet<String>,
        tests: Tests<'_>,
    ) -> Self {
        let mut idx = Self {
            structs: BTreeMap::new(),
            aliases: BTreeMap::new(),
            alias_depth: Default::default(),
            enums: BTreeMap::new(),
            consts: BTreeMap::new(),
            specs: BTreeMap::new(),
            spec_impls: BTreeMap::new(),
            extern_fns: BTreeMap::new(),
            used_externs: BTreeSet::new(),
            blocking_externs: BTreeSet::new(),
            extern_symbols: BTreeMap::new(),
            fns: BTreeMap::new(),
            qualified_fns: BTreeMap::new(),
            names: CallableNames::index(files),
            methods: BTreeMap::new(),
            variant_to_enum: BTreeMap::new(),
            mono_queue: VecDeque::new(),
            mono_seen: BTreeSet::new(),
            closure_instances: BTreeMap::new(),
            tag_chains: BTreeMap::new(),
            lowering_chain: BTreeSet::new(),
            next_closure_tag: 0,
            runtime_fns: BTreeMap::new(),
            helper_fns: BTreeMap::new(),
            tapes: Vec::new(),
        };

        // Pass 1: collect structs, enums, consts, specs, and extern FFI declarations.
        for f in files {
            for item in &f.items {
                match &item.kind {
                    TopItemKind::Struct(s) => {
                        idx.structs.insert(s.name.clone(), s.clone());
                    }
                    TopItemKind::TypeAlias(a) => {
                        idx.aliases.insert(a.name.clone(), a.clone());
                    }
                    TopItemKind::Enum(e) => {
                        for v in e.variants.iter().filter(|v| !v.shadows_builtin) {
                            idx.add_variant(&v.name, &e.name, f.std_module.is_some());
                        }
                        idx.enums.insert(e.name.clone(), e.clone());
                    }
                    TopItemKind::Const(c) => {
                        idx.consts
                            .insert(c.name.clone(), (c.ty.clone(), c.value.clone()));
                    }
                    TopItemKind::ExternBlock(ex) => {
                        for (i, (sig, symbol)) in ex.bindings().enumerate() {
                            if ex.is_blocking(i) {
                                idx.blocking_externs.insert(sig.name.clone());
                            }
                            idx.extern_symbols
                                .insert(sig.name.clone(), symbol.to_owned());
                            idx.extern_fns.insert(sig.name.clone(), sig.clone());
                        }
                    }
                    TopItemKind::Spec(sp) => {
                        let spec_name = sp.path.owner_key().into_owned();
                        let mut method_sigs = Vec::new();
                        for m in &sp.members {
                            match &m.kind {
                                SpecMemberKind::Struct(s) => {
                                    idx.structs.insert(s.name.clone(), s.clone());
                                }
                                SpecMemberKind::Enum(e) => {
                                    for v in &e.variants {
                                        idx.add_variant(&v.name, &e.name, f.std_module.is_some());
                                    }
                                    idx.enums.insert(e.name.clone(), e.clone());
                                }
                                SpecMemberKind::Const(c) => {
                                    idx.consts.insert(
                                        format!("{spec_name}::{}", c.name),
                                        (c.ty.clone(), c.value.clone()),
                                    );
                                }
                                SpecMemberKind::FnSig(sig)
                                    if sig
                                        .params
                                        .first()
                                        .is_some_and(|p| matches!(p, Param::Receiver { .. })) =>
                                {
                                    method_sigs.push(sig.clone());
                                }
                                _ => {}
                            }
                        }
                        if !method_sigs.is_empty() {
                            idx.specs.insert(spec_name, method_sigs);
                        }
                    }
                    _ => {}
                }
            }
        }

        // Pass 2: collect functions and `impl` methods
        for (file, f) in files.iter().enumerate() {
            for item in &f.items {
                if trout_check::is_test_attrs(&item.attrs) && !tests.any() {
                    continue;
                }
                match &item.kind {
                    TopItemKind::Fn(decl) => {
                        let export = format!("trout_{}", decl.sig.name);
                        if !specialized_exports.contains(&export) && is_general_lowerable(decl) {
                            let proven = *proven_symbols.get(&decl.sig.name).unwrap_or(&false);
                            idx.fns.insert(
                                decl.sig.name.clone(),
                                FnTemplate {
                                    qname: decl.sig.name.clone(),
                                    decl: decl.clone(),
                                    proven,
                                    unverified: item.attrs.iter().any(|a| a.name == "unverified"),
                                    receiver_type: None,
                                    owner_type: None,
                                    channel_library: f.bundled_std
                                        && f.std_module.as_deref() == Some("std::channel"),
                                    file,
                                    std_code: f.std_module.is_some(),
                                    exported: (trout_check::is_test_attrs(&item.attrs)
                                        && tests.selects(&decl.sig.name))
                                        || (f.std_module.is_none() && item.visibility.is_public()),
                                },
                            );
                        }
                    }
                    TopItemKind::Impl(imp) => {
                        let spec_name = imp.path.owner_key().into_owned();
                        let receiver_type = imp.receiver_type();
                        // Shared with the duplicate-definition check (`E0319`).
                        let target_struct = trout_check::callable_keys::impl_struct(imp, |s| {
                            idx.structs.contains_key(s)
                                || idx.enums.contains_key(s)
                                || trout_check::callable_keys::is_builtin_receiver_type(s)
                        });
                        if imp.for_type.is_some()
                            && let Some(ref sname) = target_struct
                        {
                            idx.spec_impls
                                .entry(spec_name)
                                .or_default()
                                .insert(sname.clone());
                        }
                        for m in &imp.members {
                            if let ImplMemberKind::Const(c) = &m.kind {
                                idx.consts.insert(
                                    trout_check::callable_keys::static_call_path(imp, &c.name),
                                    (c.ty.clone(), c.value.clone()),
                                );
                            }
                            if trout_check::is_test_attrs(&m.attrs) && !tests.any() {
                                continue;
                            }
                            if let ImplMemberKind::Fn(decl) = &m.kind {
                                let has_recv = trout_check::callable_keys::has_receiver(&decl.sig);
                                let fn_key = if has_recv {
                                    trout_check::callable_keys::member_key(
                                        target_struct.as_deref(),
                                        &decl.sig,
                                    )
                                } else {
                                    idx.names.static_member_linkage(imp, &decl.sig.name)
                                };
                                let export = format!("trout_{fn_key}");
                                if !specialized_exports.contains(&export)
                                    && is_general_lowerable(decl)
                                {
                                    let qname = trout_check::callable_keys::member_symbol(
                                        imp,
                                        &decl.sig.name,
                                    );
                                    let proven = *proven_symbols.get(&qname).unwrap_or(&false);
                                    let recv = if has_recv {
                                        target_struct.clone()
                                    } else {
                                        None
                                    };
                                    if let Some(ref sname) = recv {
                                        idx.methods.insert(
                                            (sname.clone(), decl.sig.name.clone()),
                                            fn_key.clone(),
                                        );
                                    }
                                    let template = FnTemplate {
                                        qname,
                                        decl: decl.clone(),
                                        proven,
                                        unverified: item
                                            .attrs
                                            .iter()
                                            .any(|a| a.name == "unverified")
                                            || m.attrs.iter().any(|a| a.name == "unverified"),
                                        receiver_type: recv.map(|_| receiver_type.clone()),
                                        owner_type: (!has_recv).then(|| receiver_type.clone()),
                                        channel_library: f.bundled_std
                                            && f.std_module.as_deref() == Some("std::channel"),
                                        file,
                                        std_code: f.std_module.is_some(),
                                        exported: trout_check::is_test_attrs(&m.attrs)
                                            || (f.std_module.is_none() && m.visibility.is_public()),
                                    };
                                    if !has_recv {
                                        // Calls name a static by its source path.
                                        let call_path = idx.names.static_path(imp, &decl.sig.name);
                                        idx.qualified_fns.insert(call_path, fn_key.clone());
                                    }
                                    idx.fns.insert(fn_key, template);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        // Also match structural spec implementors (structs implementing every method in `spec`).
        let spec_entries: Vec<(String, Vec<String>)> = idx
            .specs
            .iter()
            .map(|(sname, sigs)| {
                (
                    sname.clone(),
                    sigs.iter().map(|s| s.name.clone()).collect::<Vec<_>>(),
                )
            })
            .collect();
        let mut candidate_types: Vec<String> = idx.structs.keys().cloned().collect();
        candidate_types.extend(idx.enums.keys().cloned());
        for builtin in [
            "bool", "i8", "i16", "i32", "i64", "i128", "isize", "u8", "u16", "u32", "u64", "u128",
            "usize", "f32", "f64", "Str", "Bytes",
        ] {
            candidate_types.push(builtin.into());
        }
        for (spec_name, req_methods) in spec_entries {
            for sname in &candidate_types {
                if req_methods
                    .iter()
                    .all(|m| idx.methods.contains_key(&(sname.clone(), m.clone())))
                {
                    idx.spec_impls
                        .entry(spec_name.clone())
                        .or_default()
                        .insert(sname.clone());
                }
            }
        }

        // Seed monomorphization queue with all non-generic, non-higher-order general functions.
        let library_only = files.iter().all(|f| f.std_module.is_some());
        // A test that isn't selected is still compiled if a selected one calls it.
        let test_names: BTreeSet<_> = files
            .iter()
            .flat_map(|f| &f.items)
            .filter(|i| {
                i.attrs
                    .iter()
                    .any(|a| a.name == "test" || a.name == "sim_test")
            })
            .filter_map(|i| {
                if let TopItemKind::Fn(f) = &i.kind {
                    Some(&f.sig.name)
                } else {
                    None
                }
            })
            .collect();
        let roots: Vec<String> = idx
            .fns
            .iter()
            .filter(|(name, t)| {
                let wanted = if test_names.contains(name) {
                    tests.selects(name)
                } else {
                    library_only || !name.starts_with("std__")
                };
                wanted
                    && t.decl.sig.generics.iter().all(|g| g.is_effect)
                    && !fn_takes_closure_param(&t.decl)
                    && t.receiver_type.is_none()
            })
            .map(|(k, _)| k.clone())
            .collect();
        for name in roots {
            idx.enqueue_mono(name, Vec::new(), BTreeMap::new(), None);
        }

        idx
    }

    /// Whether a call lowered for `a` passes and returns what `b` expects.
    fn same_shape(&self, a: &FnSig, b: &FnSig) -> Result<bool, LowerError> {
        let none = BTreeMap::new();
        let ret = |sig: &FnSig| {
            sig.ret_type
                .as_ref()
                .map_or(Ok(ResolvedTy::Unit), |t| self.resolve_type(t, &none))
        };
        if a.params.len() != b.params.len() || ret(a)? != ret(b)? {
            return Ok(false);
        }
        for pair in a.params.iter().zip(&b.params) {
            let same = match pair {
                (Param::Receiver { mode: x, .. }, Param::Receiver { mode: y, .. }) => x == y,
                (Param::Named { mode: x, ty: t, .. }, Param::Named { mode: y, ty: u, .. }) => {
                    x == y
                        && match (t, u) {
                            (ParamType::StackPool, ParamType::StackPool) => true,
                            (ParamType::Type(t), ParamType::Type(u)) => {
                                self.resolve_type(t, &none)? == self.resolve_type(u, &none)?
                            }
                            _ => false,
                        }
                }
                _ => false,
            };
            if !same {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Queues every user method that needs no type arguments, which a build lowers only if called.
    fn enqueue_methods(&mut self) {
        let methods: Vec<_> = self
            .fns
            .iter()
            .filter(|(name, t)| {
                t.receiver_type.is_some()
                    && !name.starts_with("std__")
                    && !t.std_code
                    && t.decl.sig.generics.iter().all(|g| g.is_effect)
                    && !fn_takes_closure_param(&t.decl)
            })
            .map(|(name, _)| name.clone())
            .collect();
        for name in methods {
            self.enqueue_mono(name, Vec::new(), BTreeMap::new(), None);
        }
    }

    fn function_key(&self, path: &Path) -> Result<String, LowerError> {
        self.callable_key(&path.owner_key())
    }

    /// The function key a reference (a bare name or a path) reaches, by the resolver the
    /// checker and the verifier share ([`CallableNames`]): the top-level function that owns
    /// a bare name, else the one candidate the reference names, defined in this build. A
    /// reference with several candidates, or to a declaration or test code the build does
    /// not define, is refused rather than resolved to some other body.
    fn callable_key(&self, reference: &str) -> Result<String, LowerError> {
        match self.names.resolve(reference) {
            Resolution::Free(name) => Ok(name.to_owned()),
            Resolution::Path(path) => self.qualified_fns.get(path).cloned().ok_or_else(|| {
                let named = if path == reference {
                    format!("`{path}`")
                } else {
                    format!("`{reference}` (`{path}`)")
                };
                err(format!(
                    "{named} is not defined in the build: it is a spec declaration without an \
                     impl, or test code"
                ))
            }),
            Resolution::Ambiguous => Err(err(format!(
                "ambiguous reference `{reference}`: it names no single function; name one by \
                 its own path"
            ))),
            Resolution::NotCallable => Ok(reference.to_owned()),
        }
    }

    fn dyn_implementors(&self, spec_name: &str) -> Vec<String> {
        self.spec_impls
            .get(spec_name)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default()
    }

    fn dyn_type_tag(&self, spec_name: &str, struct_name: &str) -> Result<i64, LowerError> {
        let impls = self.dyn_implementors(spec_name);
        impls
            .iter()
            .position(|s| s == struct_name)
            .map(|i| (i + 1) as i64)
            .ok_or_else(|| {
                err(format!(
                    "struct `{struct_name}` does not implement `spec {spec_name}`"
                ))
            })
    }

    /// Returns the tag of the specialization `key` names, allocating one on first sight.
    /// Instances a callee requests from within its own recursion (it is already in the chain
    /// of the instance being lowered) are capped at `MAX_CLOSURE_INSTANCES` per type-argument
    /// list: past that, the recursion is building a new callback at each level. Instances
    /// requested from ordinary call sites are unlimited.
    fn closure_tag_for(&mut self, key: ClosureInstanceKey) -> Result<usize, LowerError> {
        let (fn_name, type_args, bindings) = key;
        let recursive = self.lowering_chain.contains(&fn_name);
        let display = self
            .fns
            .get(&fn_name)
            .map_or_else(|| fn_name.clone(), |t| t.decl.sig.name.clone());
        let instances = self
            .closure_instances
            .entry((fn_name, type_args))
            .or_default();
        if let Some((_, tag)) = instances.entries.iter().find(|(b, _)| *b == bindings) {
            return Ok(*tag);
        }
        if recursive && instances.recursive.len() >= closures::MAX_CLOSURE_INSTANCES {
            let previous = instances.recursive.last().map(|&i| &instances.entries[i].0);
            let param = bindings
                .iter()
                .find(|(name, c)| previous.and_then(|p| p.get(*name)) != Some(*c))
                .map_or("", |(name, _)| name.as_str());
            return Err(err(format!(
                "recursive function `{display}` builds a new closure for its function parameter `{param}` at each call; pass `{param}` through unchanged or use a `dyn` spec"
            )));
        }
        let tag = self.next_closure_tag;
        self.next_closure_tag += 1;
        if recursive {
            instances.recursive.push(instances.entries.len());
        }
        instances.entries.push((bindings, tag));
        self.tag_chains.insert(tag, self.lowering_chain.clone());
        Ok(tag)
    }

    fn enqueue_mono(
        &mut self,
        fn_name: String,
        type_args: Vec<ResolvedTy>,
        closure_bindings: BTreeMap<String, Closure>,
        closure_tag: Option<usize>,
    ) -> String {
        let key = MonoInstanceKey {
            fn_name,
            type_args,
            closure_bindings,
            closure_tag,
        };
        let export = key.export_name();
        if self.mono_seen.insert(export.clone()) {
            self.mono_queue.push_back(key);
        }
        export
    }

    fn resolve_type(
        &self,
        ty: &TypeExpr,
        subst: &BTreeMap<String, ResolvedTy>,
    ) -> Result<ResolvedTy, LowerError> {
        match &ty.kind {
            TypeKind::Tuple(elems) => {
                if elems.is_empty() {
                    Ok(ResolvedTy::Unit)
                } else {
                    let mut out = Vec::with_capacity(elems.len());
                    for e in elems {
                        out.push(self.resolve_type(e, subst)?);
                    }
                    Ok(ResolvedTy::Tuple(out))
                }
            }
            TypeKind::Named { path, args, .. } => {
                let owner = path.owner_key();
                let name = owner.as_ref();
                if let Some(sub) = subst.get(name) {
                    return Ok(sub.clone());
                }
                match name {
                    "unit" => Ok(ResolvedTy::Unit),
                    "TaskPool" => Ok(ResolvedTy::TaskPool),
                    "bool" => Ok(ResolvedTy::Int(IntKind::Bool)),
                    "i8" => Ok(ResolvedTy::Int(IntKind::I8)),
                    "i16" => Ok(ResolvedTy::Int(IntKind::I16)),
                    "i32" => Ok(ResolvedTy::Int(IntKind::I32)),
                    "i64" | "int" => Ok(ResolvedTy::Int(IntKind::I64)),
                    "i128" => Ok(ResolvedTy::I128),
                    "isize" => Ok(ResolvedTy::Int(IntKind::Isize)),
                    "u8" => Ok(ResolvedTy::Int(IntKind::U8)),
                    "u16" => Ok(ResolvedTy::Int(IntKind::U16)),
                    "u32" => Ok(ResolvedTy::Int(IntKind::U32)),
                    "u64" => Ok(ResolvedTy::Int(IntKind::U64)),
                    "u128" => Ok(ResolvedTy::U128),
                    "usize" => Ok(ResolvedTy::Int(IntKind::Usize)),
                    "f32" => Ok(ResolvedTy::F32),
                    "f64" | "real" => Ok(ResolvedTy::F64),
                    "Str" => Ok(ResolvedTy::Str),
                    "Bytes" => Ok(ResolvedTy::Bytes),
                    "SharedChunk" => Ok(ResolvedTy::Chunk),
                    name if PoolKind::named(name).is_some() => {
                        let elem = match args.first() {
                            Some(TypeArg::Type(t)) => self.resolve_type(t, subst)?,
                            _ => ResolvedTy::Int(IntKind::I64),
                        };
                        Ok(ResolvedTy::Pool {
                            kind: PoolKind::named(name).unwrap(),
                            elem: Box::new(elem),
                            typed: !args.is_empty(),
                        })
                    }
                    "Box" => match args.first() {
                        Some(TypeArg::Type(inner)) => self.resolve_type(inner, subst),
                        _ => Err(err("`Box[...]` requires a target type argument")),
                    },
                    "PoolFull" | "Utf8Error" => Ok(ResolvedTy::Enum {
                        name: name.into(),
                        type_args: vec![],
                    }),
                    "Slice" => {
                        let elem = match args.first() {
                            Some(TypeArg::Type(t)) => self.resolve_type(t, subst)?,
                            _ => ResolvedTy::Int(IntKind::I64),
                        };
                        Ok(ResolvedTy::Slice(Box::new(elem)))
                    }
                    "Option" => {
                        let inner = match args.first() {
                            Some(TypeArg::Type(t)) => self.resolve_type(t, subst)?,
                            _ => ResolvedTy::Int(IntKind::I64),
                        };
                        Ok(ResolvedTy::Enum {
                            name: "Option".into(),
                            type_args: vec![inner],
                        })
                    }
                    "Result" => {
                        let ok_ty = match args.first() {
                            Some(TypeArg::Type(t)) => self.resolve_type(t, subst)?,
                            _ => ResolvedTy::Int(IntKind::I64),
                        };
                        let err_ty = match args.get(1) {
                            Some(TypeArg::Type(t)) => self.resolve_type(t, subst)?,
                            _ => ResolvedTy::Int(IntKind::I64),
                        };
                        Ok(ResolvedTy::Enum {
                            name: "Result".into(),
                            type_args: vec![ok_ty, err_ty],
                        })
                    }
                    other if self.structs.contains_key(other) => {
                        let mut rargs = Vec::new();
                        for a in args {
                            if let TypeArg::Type(t) = a {
                                rargs.push(self.resolve_type(t, subst)?);
                            }
                        }
                        Ok(ResolvedTy::Struct {
                            name: other.to_string(),
                            type_args: rargs,
                        })
                    }
                    other if self.enums.contains_key(other) => {
                        let mut rargs = Vec::new();
                        for a in args {
                            if let TypeArg::Type(t) = a {
                                rargs.push(self.resolve_type(t, subst)?);
                            }
                        }
                        Ok(ResolvedTy::Enum {
                            name: other.to_string(),
                            type_args: rargs,
                        })
                    }
                    other => {
                        let Some((alias, target)) = self
                            .aliases
                            .get(other)
                            .and_then(|a| Some((a, a.target.as_ref()?)))
                        else {
                            return Err(err(format!("unsupported type `{other}` in general MIR")));
                        };
                        let depth = self.alias_depth.get();
                        if depth == 64 {
                            return Err(err(format!("type alias `{other}` names itself")));
                        }
                        let mut inner = BTreeMap::new();
                        for (g, a) in alias.generics.iter().zip(args) {
                            if let TypeArg::Type(t) = a {
                                inner.insert(g.name.clone(), self.resolve_type(t, subst)?);
                            }
                        }
                        self.alias_depth.set(depth + 1);
                        let resolved = self.resolve_type(target, &inner);
                        self.alias_depth.set(depth);
                        resolved
                    }
                }
            }
            TypeKind::Dyn(path) => Ok(ResolvedTy::DynSpec(path.owner_key().into_owned())),
            TypeKind::Fn { .. } => Ok(ResolvedTy::FnClosure),
            _ => Err(err("unsupported non-scalar/aggregate type in general MIR")),
        }
    }

    fn struct_fields(
        &self,
        name: &str,
        type_args: &[ResolvedTy],
    ) -> Result<Vec<(String, ResolvedTy, u64)>, LowerError> {
        let decl = self
            .structs
            .get(name)
            .ok_or_else(|| err(format!("unknown struct `{name}`")))?;
        let mut subst = BTreeMap::new();
        for (gp, ta) in decl
            .generics
            .iter()
            .filter(|g| !g.is_effect)
            .zip(type_args.iter())
        {
            subst.insert(gp.name.clone(), ta.clone());
        }
        let mut out = Vec::new();
        let mut offset = 0u64;
        for f in &decl.fields {
            let fty = self.resolve_type(&f.ty, &subst)?;
            let w = self.word_count(&fty)?;
            out.push((f.name.clone(), fty, offset));
            offset += w;
        }
        Ok(out)
    }

    /// Returns `(tag_index, variant_name, field_types)` for built-in `Option`, `Result`, or user `enum`.
    fn enum_variants(
        &self,
        name: &str,
        type_args: &[ResolvedTy],
    ) -> Result<Vec<(i64, String, Vec<ResolvedTy>)>, LowerError> {
        if name == "Utf8Error" {
            return Ok(vec![
                (0, "InvalidUtf8".into(), vec![]),
                (1, "PoolFull".into(), vec![]),
            ]);
        }
        if name == "PoolFull" {
            return Ok(vec![(0, "PoolFull".into(), vec![])]);
        }
        if name == "Option" {
            let inner = type_args
                .first()
                .cloned()
                .unwrap_or(ResolvedTy::Int(IntKind::I64));
            return Ok(vec![
                (0, "None".into(), vec![]),
                (1, "Some".into(), vec![inner]),
            ]);
        }
        if name == "Result" {
            let ok_ty = type_args
                .first()
                .cloned()
                .unwrap_or(ResolvedTy::Int(IntKind::I64));
            let err_ty = type_args
                .get(1)
                .cloned()
                .unwrap_or(ResolvedTy::Int(IntKind::I64));
            return Ok(vec![
                (0, "Err".into(), vec![err_ty]),
                (1, "Ok".into(), vec![ok_ty]),
            ]);
        }
        let decl = self
            .enums
            .get(name)
            .ok_or_else(|| err(format!("unknown enum `{name}`")))?;
        let mut subst = BTreeMap::new();
        for (gp, ta) in decl
            .generics
            .iter()
            .filter(|g| !g.is_effect)
            .zip(type_args.iter())
        {
            subst.insert(gp.name.clone(), ta.clone());
        }
        let mut out = Vec::new();
        for (idx, v) in decl.variants.iter().enumerate() {
            let mut ftys = Vec::new();
            for f in &v.fields {
                ftys.push(self.resolve_type(f, &subst)?);
            }
            out.push((idx as i64, v.name.clone(), ftys));
        }
        Ok(out)
    }

    fn word_count(&self, ty: &ResolvedTy) -> Result<u64, LowerError> {
        match ty {
            ResolvedTy::Unit | ResolvedTy::StrLit | ResolvedTy::FnClosure => Ok(0),
            ResolvedTy::TaskPool
            | ResolvedTy::Int(_)
            | ResolvedTy::F32
            | ResolvedTy::F64
            | ResolvedTy::StackPool
            | ResolvedTy::Chunk => Ok(1),
            ResolvedTy::I128
            | ResolvedTy::U128
            | ResolvedTy::Slice(_)
            | ResolvedTy::Str
            | ResolvedTy::Bytes
            | ResolvedTy::DynSpec(_) => Ok(2),
            ResolvedTy::Pool { .. } | ResolvedTy::PoolKey(..) | ResolvedTy::Span(_) => Ok(3),
            ResolvedTy::Tuple(elems) => {
                let mut total = 0;
                for e in elems {
                    total += self.word_count(e)?;
                }
                Ok(total)
            }
            ResolvedTy::Struct { name, type_args } => {
                let fields = self.struct_fields(name, type_args)?;
                let mut total = 0;
                for (_, fty, _) in fields {
                    total += self.word_count(&fty)?;
                }
                Ok(total.max(1))
            }
            ResolvedTy::Enum { name, type_args } => {
                let variants = self.enum_variants(name, type_args)?;
                let mut max_payload = 0u64;
                for (_, _, ftys) in variants {
                    let mut sum = 0u64;
                    for ft in ftys {
                        sum += self.word_count(&ft)?;
                    }
                    max_payload = max_payload.max(sum);
                }
                Ok(1 + max_payload)
            }
        }
    }
}

fn fn_takes_closure_param(decl: &FnDecl) -> bool {
    decl.sig.params.iter().any(|p| {
        matches!(
            p,
            Param::Named {
                ty: ParamType::Type(TypeExpr {
                    kind: TypeKind::Fn { .. },
                    ..
                }),
                ..
            }
        )
    })
}

fn is_general_lowerable(decl: &FnDecl) -> bool {
    for p in &decl.sig.params {
        match p {
            Param::Receiver { .. } => {}
            Param::Named { ty, .. } => match ty {
                ParamType::StackPool => {}
                ParamType::Type(te) => {
                    if type_uses_unlowerable_runtime_type(te) {
                        return false;
                    }
                }
            },
        }
    }
    if let Some(rt) = &decl.sig.ret_type
        && type_uses_unlowerable_runtime_type(rt)
    {
        return false;
    }
    true
}

fn type_uses_unlowerable_runtime_type(te: &TypeExpr) -> bool {
    match &te.kind {
        TypeKind::Named { path, args, .. } => {
            if matches!(
                path.last_ident(),
                "String"
                    | "TaskGraph"
                    | "Context"
                    | "DetachedHandle"
                    | "DetachedSpan"
                    | "HttpClient"
            ) {
                return true;
            }
            args.iter().any(|a| match a {
                TypeArg::Type(t) => type_uses_unlowerable_runtime_type(t),
                TypeArg::Effect(_) => false,
            })
        }
        TypeKind::Tuple(es) => es.iter().any(type_uses_unlowerable_runtime_type),
        TypeKind::Fn { params, ret, .. } => {
            params.iter().any(type_uses_unlowerable_runtime_type)
                || ret
                    .as_deref()
                    .is_some_and(type_uses_unlowerable_runtime_type)
        }
        TypeKind::Array { .. } => true,
        TypeKind::Dyn(_) => false,
    }
}

fn emit_ffi_wrappers(
    index: &mut WorkspaceIndex,
) -> Result<(Vec<MirExternFn>, Vec<MirFn>), LowerError> {
    let mut extern_fns = Vec::new();
    let mut wrappers = Vec::new();
    let blocking: Vec<String> = index.blocking_externs.iter().cloned().collect();
    if blocking.len() > BLOCKING_FFI_MAX_ADAPTERS {
        return Err(err(
            "too many `@blocking` extern functions: the worker registry holds 256",
        ));
    }
    index.used_externs.extend(blocking.iter().cloned());
    let extern_sigs: Vec<FnSig> = index
        .used_externs
        .iter()
        .filter_map(|name| index.extern_fns.get(name).cloned())
        .collect();
    let mut imported = BTreeSet::new();
    for sig in &extern_sigs {
        let symbol = index
            .extern_symbols
            .get(&sig.name)
            .cloned()
            .unwrap_or_else(|| sig.name.clone());
        let (ext_decl, wrapper_fn) = synthesize_ffi_wrapper(sig, &symbol, index)?;
        // Several Trout names may bind one C symbol; it is imported once.
        if imported.insert(symbol) {
            extern_fns.push(ext_decl);
        }
        wrappers.push(wrapper_fn);
    }
    for name in &blocking {
        wrappers.push(blocking_adapter(name));
    }
    Ok((extern_fns, wrappers))
}

/// Worker ids a host can register for `@blocking` externs.
const BLOCKING_FFI_MAX_ADAPTERS: usize = 256;

/// Prefix of the exported C entry point that runs a `@blocking` extern, guards included, on a
/// blocking-pool worker.
pub const BLOCKING_ADAPTER_PREFIX: &str = "trout_ffi_blocking_";

/// `int64_t trout_ffi_blocking_<name>(int64_t)`: the guarded wrapper behind a C-callable name,
/// so a host registers it with `trout_rt_blocking_register_ffi` and the `req`/`ens` guards
/// still run on the worker.
fn blocking_adapter(name: &str) -> MirFn {
    let mut locals = BTreeMap::new();
    locals.insert("r".to_string(), MirType::I64);
    MirFn {
        name: format!("ffi::blocking::{name}"),
        export_name: format!("{BLOCKING_ADAPTER_PREFIX}{name}"),
        params: vec![MirParam {
            name: "arg.v".into(),
            ty: MirType::I64,
            readonly: true,
            noalias: NoAliasJustification::None,
        }],
        ret_ty: MirType::I64,
        locals,
        blocks: vec![MirBlock {
            label: "entry".into(),
            stmts: vec![MirStmt::Call {
                dst: Some("r".into()),
                callee: ffi_wrapper_symbol(name).into(),
                args: vec![(MirOperand::Local("arg.v".into()), MirType::I64)],
            }],
            term: MirTerminator::ReturnVal(MirOperand::Local("r".into())),
        }],
        proven_verified: false,
        exported: true,
    }
}

/// The C imports and guarded wrappers for the named `trusted extern` functions, for lowerings
/// (such as async frames) that emit their own calls.
pub(crate) fn lower_ffi_wrappers(
    files: &[SourceFile],
    used: &BTreeSet<String>,
) -> Result<(Vec<MirExternFn>, Vec<MirFn>), LowerError> {
    let none = BTreeMap::new();
    let mut index = WorkspaceIndex::new(files, &none, &BTreeSet::new(), Tests::None);
    index.used_externs.extend(used.iter().cloned());
    emit_ffi_wrappers(&mut index)
}

pub(crate) fn ffi_wrapper_name(name: &str) -> String {
    ffi_wrapper_symbol(name)
}

pub(crate) fn lower_general_functions(
    files: &[SourceFile],
    proven_symbols: &BTreeMap<String, bool>,
    specialized_exports: &BTreeSet<String>,
    tests: Tests<'_>,
    // Collects an error per function when present. Otherwise the first one ends the build.
    mut errors: Option<&mut Vec<LowerError>>,
) -> Result<(Vec<MirFn>, Vec<MirExternFn>), LowerError> {
    let mut index = WorkspaceIndex::new(files, proven_symbols, specialized_exports, tests);
    if errors.is_some() {
        index.enqueue_methods();
    }
    let mut out = Vec::new();
    let mut ambient = BTreeSet::new();

    while let Some(key) = index.mono_queue.pop_front() {
        let tmpl = index
            .fns
            .get(&key.fn_name)
            .cloned()
            .ok_or_else(|| err(format!("unknown function `{}`", key.fn_name)))?;
        let mut subst = BTreeMap::new();
        for (gp, ta) in tmpl
            .decl
            .sig
            .generics
            .iter()
            .filter(|g| !g.is_effect)
            .zip(key.type_args.iter())
        {
            subst.insert(gp.name.clone(), ta.clone());
        }
        // An instance's chain is its requester's chain plus itself; untagged instances are
        // shared by every caller, so they start a fresh chain.
        let mut chain = key
            .closure_tag
            .and_then(|tag| index.tag_chains.get(&tag).cloned())
            .unwrap_or_default();
        chain.insert(key.fn_name.clone());
        index.lowering_chain = chain;
        let mfn = lower_single_fn(
            &tmpl,
            &key.export_name(),
            &subst,
            &key.closure_bindings,
            &mut index,
        )
        .map_err(|e| e.or_at(tmpl.file, tmpl.decl.sig.span).within(&tmpl.qname));
        let mut mfn = match (mfn, &mut errors) {
            (Ok(mfn), _) => mfn,
            (Err(e), Some(errors)) => {
                errors.push(e);
                continue;
            }
            (Err(e), None) => return Err(e),
        };
        // Monomorphized instances are never exported: C callers cannot name them.
        mfn.exported = mfn.export_name == "trout_main"
            || (tmpl.exported && key.type_args.is_empty() && key.closure_bindings.is_empty());
        if tmpl.decl.sig.effects.iter().any(|e| {
            trout_check::TroutManifest::is_ambient_effect(&e.name)
                && !matches!(e.name.as_str(), "Thread" | "Mem")
        }) {
            ambient.insert(mfn.export_name.clone());
        }
        out.push(mfn);
    }

    match errors {
        Some(errors) => {
            // A function that failed to lower has no tape.
            if errors.is_empty() {
                errors.extend(regions::solve(&index.tapes));
            }
        }
        None => {
            if let Some(e) = regions::solve(&index.tapes).next() {
                return Err(e);
            }
        }
    }

    // Emit C ABI imports and compiler-synthesized executable `req`/`ens` FFI wrappers.
    let (mut extern_fns, wrappers) = emit_ffi_wrappers(&mut index)?;
    out.extend(wrappers);

    out.extend(index.helper_fns.into_values());
    index.helper_fns = BTreeMap::new();
    if index.runtime_fns.contains_key("trout_rt_thread_pair")
        || index.runtime_fns.contains_key("trout_rt_executor_submit")
    {
        threads::check_worker_calls(&out, &ambient, &index)?;
    }
    extern_fns.extend(index.runtime_fns.into_values());
    Ok((out, extern_fns))
}

#[derive(Debug, Clone)]
enum LoweredVal {
    Unit,
    Scalar { op: MirOperand, ty: ResolvedTy },
    AggregatePtr { ptr_local: String, ty: ResolvedTy },
    StrConst(String),
}

impl LoweredVal {
    fn ty(&self) -> ResolvedTy {
        match self {
            Self::Unit => ResolvedTy::Unit,
            Self::Scalar { ty, .. } | Self::AggregatePtr { ty, .. } => ty.clone(),
            Self::StrConst(_) => ResolvedTy::StrLit,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct VarBinding {
    mir_name: String,
    ty: ResolvedTy,
    is_ptr_to_scalar: bool, // true if scalar param passed by `mut` pointer
}

struct FnLowerer<'a> {
    index: &'a mut WorkspaceIndex,
    channel_library: bool,
    /// Lowering std code: bare variant names resolve only among built-in and std enums.
    std_code: bool,
    /// Enum heads (`Option`, `Result`, a user enum) of expected types whose type arguments
    /// are not yet bound, keyed by the span of the expression that receives them. A bare
    /// variant there resolves to that enum, as `trout check` does.
    variant_heads: BTreeMap<(usize, usize), String>,
    capture_context: String,
    subst: BTreeMap<String, ResolvedTy>,
    task: Option<scope::Child>,
    inline: Vec<scope::InlineReturn>,
    group_scope: Option<task_group::GroupScopeCtx>,
    ret_ty: ResolvedTy,
    ret_out_ptr: Option<String>,
    locals: BTreeMap<String, MirType>,
    vars: BTreeMap<String, VarBinding>,
    closures: BTreeMap<String, Closure>,
    blocks: Vec<MirBlock>,
    cur_label: String,
    cur_stmts: Vec<MirStmt>,
    terminated: bool,
    tmp_id: usize,
    bb_id: usize,
    regions: Regions,
    loop_stack: Vec<(String, String, usize)>, // (continue_bb, break_bb)
    /// `ens` clauses of an `@unverified` function, checked at every return (trap 102).
    ens_guards: Vec<Expr>,
}

impl<'a> FnLowerer<'a> {
    fn fresh_local(&mut self, prefix: &str, ty: MirType) -> String {
        let name = format!("{prefix}_{}", self.tmp_id);
        self.tmp_id += 1;
        self.locals.insert(name.clone(), ty);
        if matches!(ty, MirType::PtrI64 | MirType::PtrF64 | MirType::PoolPtr) {
            self.regions.fresh(&name);
        }
        name
    }

    fn fresh_bb(&mut self, prefix: &str) -> String {
        let name = format!("{prefix}_{}", self.bb_id);
        self.bb_id += 1;
        name
    }

    fn emit(&mut self, stmt: MirStmt) {
        self.regions.follow(&stmt, &self.locals);
        if !self.terminated {
            self.cur_stmts.push(stmt);
        }
    }

    fn terminate(&mut self, mut term: MirTerminator) {
        if !self.terminated {
            if matches!(term, MirTerminator::Return | MirTerminator::ReturnVal(_)) {
                if let Some(to) = self.inline.last().cloned() {
                    self.emit_group_teardown_for_return(to.depth);
                    self.drop_scopes_from(to.depth);
                    if let (MirTerminator::ReturnVal(val), Some(dst)) = (&term, to.scalar) {
                        self.emit(MirStmt::Assign {
                            dst,
                            val: val.clone(),
                        });
                    }
                    term = MirTerminator::Jump(to.label);
                } else {
                    self.emit_group_teardown_for_return(0);
                    self.drop_scopes_from(0);
                }
            }
            let stmts = std::mem::take(&mut self.cur_stmts);
            let label = self.cur_label.clone();
            self.blocks.push(MirBlock { label, stmts, term });
            self.terminated = true;
        }
    }

    fn start_block(&mut self, label: String) {
        if !self.terminated {
            self.terminate(MirTerminator::Jump(label.clone()));
        }
        self.cur_label = label;
        self.cur_stmts.clear();
        self.terminated = false;
    }

    fn finish(mut self) -> Vec<MirBlock> {
        if !self.terminated {
            match self.ret_ty {
                ResolvedTy::Unit => self.terminate(MirTerminator::Return),
                ResolvedTy::Int(_) => {
                    self.terminate(MirTerminator::ReturnVal(MirOperand::ConstI64(0)))
                }
                ResolvedTy::F32 => {
                    self.terminate(MirTerminator::ReturnVal(MirOperand::f32_const(0.0)))
                }
                ResolvedTy::F64 => {
                    self.terminate(MirTerminator::ReturnVal(MirOperand::f64_const(0.0)))
                }
                _ => self.terminate(MirTerminator::Return),
            }
        }
        self.blocks
    }

    fn alloc_aggregate(&mut self, prefix: &str, ty: &ResolvedTy) -> Result<String, LowerError> {
        let words = self.index.word_count(ty)?;
        let ptr = self.fresh_local(prefix, MirType::PtrI64);
        self.emit(MirStmt::StackAllocWords {
            dst: ptr.clone(),
            words: words.max(1),
        });
        Ok(ptr)
    }

    fn store_val_into_words(
        &mut self,
        val: &LoweredVal,
        dst_ptr: &str,
        base_word_offset: u64,
    ) -> Result<(), LowerError> {
        let src = self.value_region(val);
        let why = if self.ret_out_ptr.as_deref() == Some(dst_ptr) {
            "it is returned"
        } else {
            "it is stored in a variable that lives longer"
        };
        let slot = self.regions.slot(dst_ptr);
        self.regions.check_depth(src, slot, why);
        if src != regions::Origin::Static {
            let holds_views = self.index.holds_views(&val.ty());
            self.regions.mark_value(dst_ptr, src, holds_views);
        }
        match val {
            LoweredVal::Unit => Ok(()),
            LoweredVal::StrConst(text) => {
                let mat = self.materialize_str_const(text)?;
                self.store_val_into_words(&mat, dst_ptr, base_word_offset)
            }
            LoweredVal::Scalar { op, ty } => {
                if ty.is_f32() {
                    let bits = self.fresh_local("f32_2i", MirType::I64);
                    self.emit(MirStmt::BitcastF32ToI64 {
                        dst: bits.clone(),
                        val: op.clone(),
                    });
                    self.emit(MirStmt::StoreI64 {
                        base: dst_ptr.to_string(),
                        idx: MirOperand::ConstI64(base_word_offset as i64),
                        val: MirOperand::Local(bits),
                        bounds_proven: true,
                    });
                } else if ty.is_f64() {
                    let bits = self.fresh_local("f2i", MirType::I64);
                    self.emit(MirStmt::BitcastF64ToI64 {
                        dst: bits.clone(),
                        val: op.clone(),
                    });
                    self.emit(MirStmt::StoreI64 {
                        base: dst_ptr.to_string(),
                        idx: MirOperand::ConstI64(base_word_offset as i64),
                        val: MirOperand::Local(bits),
                        bounds_proven: true,
                    });
                } else {
                    self.emit(MirStmt::StoreI64 {
                        base: dst_ptr.to_string(),
                        idx: MirOperand::ConstI64(base_word_offset as i64),
                        val: op.clone(),
                        bounds_proven: true,
                    });
                }
                Ok(())
            }
            LoweredVal::AggregatePtr { ptr_local, ty } => {
                if matches!(
                    ty,
                    ResolvedTy::Slice(_) | ResolvedTy::Str | ResolvedTy::Bytes
                ) {
                    let p_tmp = self.fresh_local("sl_p", MirType::PtrI64);
                    let l_tmp = self.fresh_local("sl_l", MirType::I64);
                    self.emit(MirStmt::LoadPtr {
                        dst: p_tmp.clone(),
                        base: ptr_local.clone(),
                        idx: MirOperand::ConstI64(0),
                    });
                    self.emit(MirStmt::LoadI64 {
                        dst: l_tmp.clone(),
                        base: ptr_local.clone(),
                        idx: MirOperand::ConstI64(1),
                        bounds_proven: true,
                    });
                    self.emit(MirStmt::StorePtr {
                        base: dst_ptr.to_string(),
                        idx: MirOperand::ConstI64(base_word_offset as i64),
                        val: MirOperand::Local(p_tmp),
                    });
                    self.emit(MirStmt::StoreI64 {
                        base: dst_ptr.to_string(),
                        idx: MirOperand::ConstI64((base_word_offset + 1) as i64),
                        val: MirOperand::Local(l_tmp),
                        bounds_proven: true,
                    });
                    return Ok(());
                }
                if matches!(ty, ResolvedTy::DynSpec(_)) {
                    let t_tmp = self.fresh_local("dyn_t", MirType::I64);
                    let p_tmp = self.fresh_local("dyn_p", MirType::PtrI64);
                    self.emit(MirStmt::LoadI64 {
                        dst: t_tmp.clone(),
                        base: ptr_local.clone(),
                        idx: MirOperand::ConstI64(0),
                        bounds_proven: true,
                    });
                    self.emit(MirStmt::LoadPtr {
                        dst: p_tmp.clone(),
                        base: ptr_local.clone(),
                        idx: MirOperand::ConstI64(1),
                    });
                    self.emit(MirStmt::StoreI64 {
                        base: dst_ptr.to_string(),
                        idx: MirOperand::ConstI64(base_word_offset as i64),
                        val: MirOperand::Local(t_tmp),
                        bounds_proven: true,
                    });
                    self.emit(MirStmt::StorePtr {
                        base: dst_ptr.to_string(),
                        idx: MirOperand::ConstI64((base_word_offset + 1) as i64),
                        val: MirOperand::Local(p_tmp),
                    });
                    return Ok(());
                }
                let words = self.index.word_count(ty)?;
                for w in 0..words {
                    let tmp = self.fresh_local("cp", MirType::I64);
                    self.emit(MirStmt::LoadI64 {
                        dst: tmp.clone(),
                        base: ptr_local.clone(),
                        idx: MirOperand::ConstI64(w as i64),
                        bounds_proven: true,
                    });
                    self.emit(MirStmt::StoreI64 {
                        base: dst_ptr.to_string(),
                        idx: MirOperand::ConstI64((base_word_offset + w) as i64),
                        val: MirOperand::Local(tmp),
                        bounds_proven: true,
                    });
                }
                Ok(())
            }
        }
    }

    fn load_val_from_words(
        &mut self,
        src_ptr: &str,
        base_word_offset: u64,
        ty: &ResolvedTy,
    ) -> Result<LoweredVal, LowerError> {
        match ty {
            ResolvedTy::Unit => Ok(LoweredVal::Unit),
            ResolvedTy::Int(_) => {
                let dst = self.fresh_local("ld", MirType::I64);
                self.emit(MirStmt::LoadI64 {
                    dst: dst.clone(),
                    base: src_ptr.to_string(),
                    idx: MirOperand::ConstI64(base_word_offset as i64),
                    bounds_proven: true,
                });
                Ok(LoweredVal::Scalar {
                    op: MirOperand::Local(dst),
                    ty: ty.clone(),
                })
            }
            ResolvedTy::F32 => {
                let bits = self.fresh_local("ld_f32_bits", MirType::I64);
                self.emit(MirStmt::LoadI64 {
                    dst: bits.clone(),
                    base: src_ptr.to_string(),
                    idx: MirOperand::ConstI64(base_word_offset as i64),
                    bounds_proven: true,
                });
                let f = self.fresh_local("i2f32", MirType::F32);
                self.emit(MirStmt::BitcastI64ToF32 {
                    dst: f.clone(),
                    val: MirOperand::Local(bits),
                });
                Ok(LoweredVal::Scalar {
                    op: MirOperand::Local(f),
                    ty: ResolvedTy::F32,
                })
            }
            ResolvedTy::F64 => {
                let bits = self.fresh_local("ld_bits", MirType::I64);
                self.emit(MirStmt::LoadI64 {
                    dst: bits.clone(),
                    base: src_ptr.to_string(),
                    idx: MirOperand::ConstI64(base_word_offset as i64),
                    bounds_proven: true,
                });
                let f = self.fresh_local("i2f", MirType::F64);
                self.emit(MirStmt::BitcastI64ToF64 {
                    dst: f.clone(),
                    val: MirOperand::Local(bits),
                });
                Ok(LoweredVal::Scalar {
                    op: MirOperand::Local(f),
                    ty: ResolvedTy::F64,
                })
            }
            _ if ty.is_aggregate() => {
                let dst = self.alloc_aggregate("agg_cp", ty)?;
                let src = self.regions.origin(src_ptr);
                let holds_views = self.index.holds_views(ty);
                self.regions.mark_value(&dst, src, holds_views);
                if matches!(
                    ty,
                    ResolvedTy::Slice(_) | ResolvedTy::Str | ResolvedTy::Bytes
                ) {
                    let p_tmp = self.fresh_local("sl_p", MirType::PtrI64);
                    let l_tmp = self.fresh_local("sl_l", MirType::I64);
                    self.emit(MirStmt::LoadPtr {
                        dst: p_tmp.clone(),
                        base: src_ptr.to_string(),
                        idx: MirOperand::ConstI64(base_word_offset as i64),
                    });
                    self.emit(MirStmt::LoadI64 {
                        dst: l_tmp.clone(),
                        base: src_ptr.to_string(),
                        idx: MirOperand::ConstI64((base_word_offset + 1) as i64),
                        bounds_proven: true,
                    });
                    self.emit(MirStmt::StorePtr {
                        base: dst.clone(),
                        idx: MirOperand::ConstI64(0),
                        val: MirOperand::Local(p_tmp),
                    });
                    self.emit(MirStmt::StoreI64 {
                        base: dst.clone(),
                        idx: MirOperand::ConstI64(1),
                        val: MirOperand::Local(l_tmp),
                        bounds_proven: true,
                    });
                    return Ok(LoweredVal::AggregatePtr {
                        ptr_local: dst,
                        ty: ty.clone(),
                    });
                }
                if matches!(ty, ResolvedTy::DynSpec(_)) {
                    let t_tmp = self.fresh_local("dyn_t", MirType::I64);
                    let p_tmp = self.fresh_local("dyn_p", MirType::PtrI64);
                    self.emit(MirStmt::LoadI64 {
                        dst: t_tmp.clone(),
                        base: src_ptr.to_string(),
                        idx: MirOperand::ConstI64(base_word_offset as i64),
                        bounds_proven: true,
                    });
                    self.emit(MirStmt::LoadPtr {
                        dst: p_tmp.clone(),
                        base: src_ptr.to_string(),
                        idx: MirOperand::ConstI64((base_word_offset + 1) as i64),
                    });
                    self.emit(MirStmt::StoreI64 {
                        base: dst.clone(),
                        idx: MirOperand::ConstI64(0),
                        val: MirOperand::Local(t_tmp),
                        bounds_proven: true,
                    });
                    self.emit(MirStmt::StorePtr {
                        base: dst.clone(),
                        idx: MirOperand::ConstI64(1),
                        val: MirOperand::Local(p_tmp),
                    });
                    return Ok(LoweredVal::AggregatePtr {
                        ptr_local: dst,
                        ty: ty.clone(),
                    });
                }
                let words = self.index.word_count(ty)?;
                for w in 0..words {
                    let tmp = self.fresh_local("cp", MirType::I64);
                    self.emit(MirStmt::LoadI64 {
                        dst: tmp.clone(),
                        base: src_ptr.to_string(),
                        idx: MirOperand::ConstI64((base_word_offset + w) as i64),
                        bounds_proven: true,
                    });
                    self.emit(MirStmt::StoreI64 {
                        base: dst.clone(),
                        idx: MirOperand::ConstI64(w as i64),
                        val: MirOperand::Local(tmp),
                        bounds_proven: true,
                    });
                }
                Ok(LoweredVal::AggregatePtr {
                    ptr_local: dst,
                    ty: ty.clone(),
                })
            }
            _ => Err(err("cannot load non-runtime value")),
        }
    }

    fn check_ens_guards(&mut self, val: &LoweredVal) -> Result<(), LowerError> {
        let guards = std::mem::take(&mut self.ens_guards);
        let saved = self.vars.get("ret").cloned();
        if let LoweredVal::Scalar { op, .. } = val {
            let loc = self.fresh_local("ens_ret", self.ret_ty.scalar_mir_type());
            self.emit(MirStmt::Assign {
                dst: loc.clone(),
                val: op.clone(),
            });
            self.vars.insert(
                "ret".to_string(),
                VarBinding {
                    mir_name: loc,
                    ty: self.ret_ty.clone(),
                    is_ptr_to_scalar: false,
                },
            );
        } else if self.ret_ty != ResolvedTy::Unit {
            return Err(err(
                "`ens` on an `@unverified` function is only supported for scalar returns",
            ));
        }
        for g in &guards {
            let cv = self.lower_expr(g, Some(&ResolvedTy::Int(IntKind::Bool)))?;
            let LoweredVal::Scalar { op, .. } = cv else {
                return Err(err("`ens` contract must evaluate to a boolean"));
            };
            self.emit_trap_if_zero(op, 102);
        }
        match saved {
            Some(b) => self.vars.insert("ret".to_string(), b),
            None => self.vars.remove("ret"),
        };
        self.ens_guards = guards;
        Ok(())
    }

    fn emit_return_val(&mut self, val: LoweredVal) -> Result<(), LowerError> {
        if self.ret_ty == ResolvedTy::Unit {
            self.terminate(MirTerminator::Return);
            return Ok(());
        }
        Self::validate_type(&self.ret_ty, &val.ty())?;
        if !self.ens_guards.is_empty() {
            self.check_ens_guards(&val)?;
        }
        if let Some(out_ptr) = self.ret_out_ptr.clone() {
            self.store_val_into_words(&val, &out_ptr, 0)?;
            self.terminate(MirTerminator::Return);
            return Ok(());
        }
        match val {
            LoweredVal::Scalar { op, .. } => {
                self.terminate(MirTerminator::ReturnVal(op));
                Ok(())
            }
            _ => Err(err("type mismatch in scalar return")),
        }
    }

    fn lower_block(
        &mut self,
        blk: &Block,
        expected: Option<&ResolvedTy>,
    ) -> Result<LoweredVal, LowerError> {
        let saved_vars = self.vars.clone();
        let saved_closures = self.closures.clone();
        self.regions.scopes.push(None);
        self.regions.file_owners.push(Vec::new());
        let at = self.regions.at;
        for st in &blk.stmts {
            if self.terminated {
                break;
            }
            self.regions.at = st.span;
            self.lower_stmt(st)?;
        }
        if let Some(tail) = &blk.tail {
            self.regions.at = tail.span;
        }
        let res = if self.terminated {
            LoweredVal::Unit
        } else if let Some(tail) = &blk.tail {
            self.lower_expr(tail, expected)?
        } else {
            LoweredVal::Unit
        };
        self.vars = saved_vars;
        self.closures = saved_closures;
        let outer = self.regions.scopes.len() - 1;
        if !self.terminated {
            let src = self.value_region(&res);
            self.regions
                .check_depth(src, outer, "it is the value of the block that owns it");
            self.drop_scopes_from(outer);
        }
        self.regions.at = at;
        self.regions.scopes.pop();
        self.regions.file_owners.pop();
        Ok(res)
    }

    fn lower_stmt(&mut self, st: &Stmt) -> Result<(), LowerError> {
        match &st.kind {
            StmtKind::Let {
                pattern, ty, value, ..
            } => {
                // Zero-allocation inline closure binding: `let f = |x| expr`
                if let ExprKind::Closure {
                    params,
                    modes,
                    body,
                } = &value.kind
                    && let Pattern::Ident(name, _) | Pattern::MutIdent(name, _) = pattern
                {
                    self.closures
                        .insert(name.clone(), self.capture(params, modes, body));
                    return Ok(());
                }
                let annot = match ty {
                    Some(t) => Some(self.index.resolve_type(t, &self.subst)?),
                    None => None,
                };
                let val = self.lower_expr(value, annot.as_ref())?;
                self.bind_pattern(pattern, val, annot.as_ref())?;
                Ok(())
            }
            StmtKind::Assign { target, op, value } => {
                self.lower_assign(target, *op, value)?;
                Ok(())
            }
            StmtKind::Expr(e) => {
                let _ = self.lower_expr(e, None)?;
                Ok(())
            }
            StmtKind::Pool { name, value } => {
                if let ExprKind::Call { callee, args } = &value.kind
                    && matches!(&callee.kind, ExprKind::Path(p) if p.display_str() == "StackPool::virtual")
                {
                    let cap = self.scalar_arg(args)?;
                    let base = self.vm_map(cap.clone(), false);
                    let ok = self.nonnull(&base);
                    self.emit_trap_if_zero(ok, 106);
                    let ptr_local = self.fresh_local("stack_pool", MirType::PoolPtr);
                    self.emit(MirStmt::StackAllocWords {
                        dst: ptr_local.clone(),
                        words: 3,
                    });
                    self.init_stack_header(&ptr_local, base, cap.clone());
                    self.own_stack_resources(&ptr_local, cap);
                    let owner = self.regions.scope_origin(&format!("pool `{name}`"));
                    self.regions.mark(&ptr_local, owner);
                    self.vars.insert(
                        name.clone(),
                        VarBinding {
                            mir_name: ptr_local,
                            ty: ResolvedTy::StackPool,
                            is_ptr_to_scalar: false,
                        },
                    );
                    return Ok(());
                }
                let cap_bytes = self
                    .extract_pool_capacity(value)
                    .filter(|n| *n <= (i32::MAX as u64) - 128)
                    .ok_or_else(|| err("invalid fixed stack-pool capacity"))?;
                let buf_words = (cap_bytes / 8).max(16) + 8;
                let pool_dst = self.fresh_local(&format!("pool_{name}"), MirType::PoolPtr);
                self.emit(MirStmt::PoolInit {
                    pool_dst: pool_dst.clone(),
                    buf_words,
                    cap_bytes,
                });
                let owner = self.regions.scope_origin(&format!("pool `{name}`"));
                self.regions.mark(&pool_dst, owner);
                self.own_stack_resources(&pool_dst, MirOperand::ConstI64(cap_bytes as i64));
                self.vars.insert(
                    name.clone(),
                    VarBinding {
                        mir_name: pool_dst,
                        ty: ResolvedTy::StackPool,
                        is_ptr_to_scalar: false,
                    },
                );
                Ok(())
            }
        }
    }

    fn extract_pool_capacity(&self, expr: &Expr) -> Option<u64> {
        if let ExprKind::Call { args, .. } = &expr.kind
            && let Some(first) = args.first()
        {
            return self.eval_const_u64(&first.expr);
        }
        None
    }

    fn eval_const_u64(&self, expr: &Expr) -> Option<u64> {
        match &expr.kind {
            ExprKind::IntLit(s) => s.replace('_', "").parse::<u64>().ok(),
            ExprKind::Grouped(inner) => self.eval_const_u64(inner),
            ExprKind::Ident(n) => self
                .index
                .consts
                .get(n)
                .and_then(|(_, e)| self.eval_const_u64(e)),
            ExprKind::Path(p) => self
                .index
                .consts
                .get(p.owner_key().as_ref())
                .and_then(|(_, e)| self.eval_const_u64(e)),
            ExprKind::Binary { op, lhs, rhs } => {
                let l = self.eval_const_u64(lhs)?;
                let r = self.eval_const_u64(rhs)?;
                match op {
                    BinOp::Add => l.checked_add(r),
                    BinOp::Sub => l.checked_sub(r),
                    BinOp::Mul => l.checked_mul(r),
                    BinOp::Div => l.checked_div(r),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn bind_pattern(
        &mut self,
        pat: &Pattern,
        val: LoweredVal,
        annot: Option<&ResolvedTy>,
    ) -> Result<(), LowerError> {
        match pat {
            Pattern::Wildcard(_) => Ok(()),
            Pattern::Ident(name, _) | Pattern::MutIdent(name, _) => {
                let mut val = val;
                if let LoweredVal::StrConst(text) = &val {
                    val = self.materialize_str_const(text)?;
                }
                let effective_ty = match (annot, val.ty()) {
                    // Preserve concrete fixed-capacity pool layout from constructor!
                    (_, vty @ ResolvedTy::Pool { .. }) => vty,
                    (Some(a), _) => a.clone(),
                    (None, vty) => vty,
                };
                if let ResolvedTy::DynSpec(ref spec_name) = effective_ty
                    && !matches!(val.ty(), ResolvedTy::DynSpec(_))
                {
                    val = self.coerce_to_dyn(val, spec_name, false)?;
                }
                if effective_ty == ResolvedTy::Unit {
                    // There is nothing to keep, but generic code can still name the value.
                    self.vars.insert(
                        name.clone(),
                        VarBinding {
                            mir_name: String::new(),
                            ty: ResolvedTy::Unit,
                            is_ptr_to_scalar: false,
                        },
                    );
                    return Ok(());
                }
                // Bind fixed-capacity pools directly without redundant stack-to-stack copy.
                if matches!(effective_ty, ResolvedTy::Pool { .. })
                    && let LoweredVal::AggregatePtr { ptr_local, .. } = val
                {
                    self.vars.insert(
                        name.clone(),
                        VarBinding {
                            mir_name: ptr_local,
                            ty: effective_ty,
                            is_ptr_to_scalar: false,
                        },
                    );
                    return Ok(());
                }
                if effective_ty.is_aggregate() {
                    let dst = self.alloc_aggregate(&format!("var_{name}"), &effective_ty)?;
                    self.store_val_into_words(&val, &dst, 0)?;
                    self.vars.insert(
                        name.clone(),
                        VarBinding {
                            mir_name: dst,
                            ty: effective_ty,
                            is_ptr_to_scalar: false,
                        },
                    );
                } else if let LoweredVal::Scalar { op, .. } = val {
                    let mty = effective_ty.scalar_mir_type();
                    let loc = self.fresh_local(&format!("var_{name}"), mty);
                    self.emit(MirStmt::Assign {
                        dst: loc.clone(),
                        val: op,
                    });
                    self.vars.insert(
                        name.clone(),
                        VarBinding {
                            mir_name: loc,
                            ty: effective_ty,
                            is_ptr_to_scalar: false,
                        },
                    );
                }
                Ok(())
            }
            Pattern::Tuple(pats, _) => {
                if let LoweredVal::AggregatePtr { ptr_local, ty } = val
                    && let ResolvedTy::Tuple(elem_tys) = ty
                {
                    let mut off = 0u64;
                    for (p, ety) in pats.iter().zip(elem_tys.iter()) {
                        let elem_val = self.load_val_from_words(&ptr_local, off, ety)?;
                        off += self.index.word_count(ety)?;
                        self.bind_pattern(p, elem_val, Some(ety))?;
                    }
                    return Ok(());
                }
                Err(err("tuple let-pattern requires tuple value"))
            }
            _ => Err(err("unsupported let-binding pattern")),
        }
    }

    fn lower_assign(
        &mut self,
        target: &Expr,
        op: AssignOp,
        value: &Expr,
    ) -> Result<(), LowerError> {
        match &target.kind {
            ExprKind::Ident(name) => {
                if self.closures.contains_key(name) {
                    return Err(stored_function());
                }
                let binding = self
                    .vars
                    .get(name)
                    .cloned()
                    .ok_or_else(|| err(format!("assignment to unknown variable `{name}`")))?;
                let mut rhs = self.lower_expr(value, Some(&binding.ty))?;
                if let ResolvedTy::DynSpec(ref spec_name) = binding.ty
                    && !matches!(rhs.ty(), ResolvedTy::DynSpec(_))
                {
                    rhs = self.coerce_to_dyn(rhs, spec_name, false)?;
                }
                if binding.ty.is_aggregate() {
                    if op != AssignOp::Eq {
                        if binding.ty.is_int128() {
                            let cur = self.read_var(&binding);
                            let new_val = self.lower_arith_op(assign_to_binop(op), cur, rhs)?;
                            self.store_val_into_words(&new_val, &binding.mir_name, 0)?;
                            return Ok(());
                        }
                        return Err(err("compound assignment unsupported on aggregates"));
                    }
                    self.store_val_into_words(&rhs, &binding.mir_name, 0)?;
                } else {
                    let new_val = if op == AssignOp::Eq {
                        rhs
                    } else {
                        let cur = self.read_var(&binding);
                        self.lower_arith_op(assign_to_binop(op), cur, rhs)?
                    };
                    let LoweredVal::Scalar { op: mop, .. } = new_val else {
                        return Err(err("expected scalar in assignment"));
                    };
                    if binding.is_ptr_to_scalar {
                        self.store_val_into_words(
                            &LoweredVal::Scalar {
                                op: mop,
                                ty: binding.ty.clone(),
                            },
                            &binding.mir_name,
                            0,
                        )?;
                    } else {
                        self.emit(MirStmt::Assign {
                            dst: binding.mir_name,
                            val: mop,
                        });
                    }
                }
                Ok(())
            }
            ExprKind::Field { .. } => {
                let (base_ptr, offset, field_ty) = self.resolve_field_lvalue(target)?;
                let rhs = self.lower_expr(value, Some(&field_ty))?;
                let final_val = if op == AssignOp::Eq {
                    rhs
                } else {
                    let cur = self.load_val_from_words(&base_ptr, offset, &field_ty)?;
                    self.lower_arith_op(assign_to_binop(op), cur, rhs)?
                };
                self.store_val_into_words(&final_val, &base_ptr, offset)
            }
            ExprKind::Bracket {
                target: slice_expr,
                items,
            } => {
                let Some(BracketItem::Expr(idx_expr)) = items.first() else {
                    return Err(err("slice assignment requires index expression"));
                };
                let slice_val = self.lower_expr(slice_expr, None)?;
                let (ptr_local, elem_ty, is_bytes) = match slice_val {
                    LoweredVal::AggregatePtr {
                        ptr_local,
                        ty: ResolvedTy::Slice(elem_ty),
                    } => {
                        let packed = *elem_ty == ResolvedTy::Int(IntKind::U8);
                        (ptr_local, *elem_ty, packed)
                    }
                    LoweredVal::AggregatePtr {
                        ptr_local,
                        ty: ResolvedTy::Bytes,
                    } => (ptr_local, ResolvedTy::Int(IntKind::U8), true),
                    _ => {
                        return Err(err(
                            "indexed assignment target must be a `Slice[T]` or `Bytes`",
                        ));
                    }
                };
                let iv = self.lower_expr(idx_expr, Some(&ResolvedTy::Int(IntKind::I64)))?;
                let LoweredVal::Scalar { op: idx_op, .. } = iv else {
                    return Err(err("slice index must be an integer"));
                };
                self.check_index(&ptr_local, &idx_op);
                let data_ptr = self.fresh_local("sl_data", MirType::PtrI64);
                self.emit(MirStmt::LoadPtr {
                    dst: data_ptr.clone(),
                    base: ptr_local,
                    idx: MirOperand::ConstI64(0),
                });
                if elem_ty.is_aggregate() {
                    let stride = self.index.word_count(&elem_ty)? as i64 * 8;
                    let off = self.math(MirBinOp::Mul, idx_op, MirOperand::ConstI64(stride));
                    let addr = self.ptr_offset(&data_ptr, off);
                    let rhs = self.lower_expr(value, Some(&elem_ty))?;
                    let final_val = if op == AssignOp::Eq {
                        rhs
                    } else if elem_ty.is_int128() {
                        let cur = self.load_val_from_words(&addr, 0, &elem_ty)?;
                        self.lower_arith_op(assign_to_binop(op), cur, rhs)?
                    } else {
                        return Err(err("aggregate element requires simple assignment"));
                    };
                    Self::check_element_type(&elem_ty, &final_val)?;
                    self.store_through(slice_expr, &final_val, Some(value));
                    return self.store_val_into_words(&final_val, &addr, 0);
                }
                let rhs = self.lower_expr(value, Some(&elem_ty))?;
                let final_val = if op == AssignOp::Eq {
                    rhs
                } else {
                    let cur = if elem_ty.is_f32() {
                        let bits = self.fresh_local("sl_cur_f32b", MirType::I64);
                        self.emit(MirStmt::LoadI64 {
                            dst: bits.clone(),
                            base: data_ptr.clone(),
                            idx: idx_op.clone(),
                            bounds_proven: false,
                        });
                        let tmp = self.fresh_local("sl_cur_f32", MirType::F32);
                        self.emit(MirStmt::BitcastI64ToF32 {
                            dst: tmp.clone(),
                            val: MirOperand::Local(bits),
                        });
                        LoweredVal::Scalar {
                            op: MirOperand::Local(tmp),
                            ty: elem_ty.clone(),
                        }
                    } else if elem_ty.is_f64() {
                        let tmp = self.fresh_local("sl_cur", MirType::F64);
                        self.emit(MirStmt::LoadF64 {
                            dst: tmp.clone(),
                            base: data_ptr.clone(),
                            idx: idx_op.clone(),
                            bounds_proven: false,
                        });
                        LoweredVal::Scalar {
                            op: MirOperand::Local(tmp),
                            ty: elem_ty.clone(),
                        }
                    } else {
                        let tmp = self.fresh_local("sl_cur", MirType::I64);
                        self.load_indexed_int(&tmp, &data_ptr, idx_op.clone(), is_bytes);
                        LoweredVal::Scalar {
                            op: MirOperand::Local(tmp),
                            ty: elem_ty.clone(),
                        }
                    };
                    self.lower_arith_op(assign_to_binop(op), cur, rhs)?
                };
                let LoweredVal::Scalar { op: val_op, .. } = final_val else {
                    return Err(err("slice element assignment requires scalar element"));
                };
                if elem_ty.is_f32() {
                    let bits = self.fresh_local("sl_f32b", MirType::I64);
                    self.emit(MirStmt::BitcastF32ToI64 {
                        dst: bits.clone(),
                        val: val_op,
                    });
                    self.emit(MirStmt::StoreI64 {
                        base: data_ptr,
                        idx: idx_op,
                        val: MirOperand::Local(bits),
                        bounds_proven: false,
                    });
                } else if elem_ty.is_f64() {
                    self.emit(MirStmt::StoreF64 {
                        base: data_ptr,
                        idx: idx_op,
                        val: val_op,
                        bounds_proven: false,
                    });
                } else if is_bytes {
                    self.emit(MirStmt::StoreU8 {
                        base: data_ptr,
                        idx: idx_op,
                        val: val_op,
                    });
                } else {
                    self.emit(MirStmt::StoreI64 {
                        base: data_ptr,
                        idx: idx_op,
                        val: val_op,
                        bounds_proven: false,
                    });
                }
                Ok(())
            }
            _ => Err(err("unsupported assignment target")),
        }
    }

    fn resolve_field_lvalue(
        &mut self,
        expr: &Expr,
    ) -> Result<(String, u64, ResolvedTy), LowerError> {
        match &expr.kind {
            ExprKind::Grouped(inner) => self.resolve_field_lvalue(inner),
            ExprKind::SelfRef => {
                let b = self
                    .vars
                    .get("self")
                    .cloned()
                    .ok_or_else(|| err("`self` referenced outside method"))?;
                Ok((b.mir_name, 0, b.ty))
            }
            ExprKind::Ident(name) => {
                let b = self
                    .vars
                    .get(name)
                    .cloned()
                    .ok_or_else(|| err(format!("unknown variable `{name}`")))?;
                if !b.ty.is_aggregate() {
                    return Err(err(format!("cannot access field on scalar `{name}`")));
                }
                Ok((b.mir_name, 0, b.ty))
            }
            ExprKind::Field { target, name } => {
                let (base_ptr, base_off, base_ty) = self.resolve_field_lvalue(target)?;
                let (rel_off, fty) = self.field_offset_and_ty(&base_ty, name)?;
                Ok((base_ptr, base_off + rel_off, fty))
            }
            _ => Err(err("field assignment requires variable root")),
        }
    }

    fn field_offset_and_ty(
        &self,
        ty: &ResolvedTy,
        field_name: &str,
    ) -> Result<(u64, ResolvedTy), LowerError> {
        match ty {
            ResolvedTy::Struct { name, type_args } => {
                let fields = self.index.struct_fields(name, type_args)?;
                for (fname, fty, off) in fields {
                    if fname == field_name {
                        return Ok((off, fty));
                    }
                }
                Err(err(format!("struct `{name}` has no field `{field_name}`"))
                    .code(LowerError::FIELD))
            }
            ResolvedTy::Tuple(elems) => {
                let idx: usize = field_name
                    .parse()
                    .map_err(|_| err(format!("invalid tuple field `.{field_name}`")))?;
                let mut off = 0u64;
                for (i, ety) in elems.iter().enumerate() {
                    if i == idx {
                        return Ok((off, ety.clone()));
                    }
                    off += self.index.word_count(ety)?;
                }
                Err(err(format!("tuple field `.{idx}` out of bounds")))
            }
            _ => Err(err(format!("type has no field `{field_name}`")).code(LowerError::FIELD)),
        }
    }

    fn read_var(&mut self, b: &VarBinding) -> LoweredVal {
        if b.ty == ResolvedTy::Unit {
            return LoweredVal::Unit;
        }
        if b.ty.is_aggregate() {
            LoweredVal::AggregatePtr {
                ptr_local: b.mir_name.clone(),
                ty: b.ty.clone(),
            }
        } else if b.is_ptr_to_scalar {
            self.load_val_from_words(&b.mir_name, 0, &b.ty)
                .unwrap_or(LoweredVal::Unit)
        } else {
            LoweredVal::Scalar {
                op: MirOperand::Local(b.mir_name.clone()),
                ty: b.ty.clone(),
            }
        }
    }

    // A later initializer can mutate a variable whose current value has
    // already been evaluated. Freeze only operands that still name that variable.
    fn snapshot(&mut self, value: LoweredVal) -> Result<LoweredVal, LowerError> {
        match value {
            LoweredVal::Scalar {
                op: MirOperand::Local(ref name),
                ref ty,
            } if self.vars.values().any(|v| &v.mir_name == name) => {
                let tmp = self.fresh_local("value", ty.scalar_mir_type());
                self.emit(MirStmt::Assign {
                    dst: tmp.clone(),
                    val: MirOperand::Local(name.clone()),
                });
                Ok(LoweredVal::Scalar {
                    op: MirOperand::Local(tmp),
                    ty: ty.clone(),
                })
            }
            LoweredVal::AggregatePtr {
                ref ptr_local,
                ref ty,
            } if self.vars.values().any(|v| &v.mir_name == ptr_local) => {
                let ptr = self.alloc_aggregate("value", ty)?;
                self.store_val_into_words(&value, &ptr, 0)?;
                Ok(LoweredVal::AggregatePtr {
                    ptr_local: ptr,
                    ty: ty.clone(),
                })
            }
            _ => Ok(value),
        }
    }

    /// Lowers `expr` against `formal`. When `formal` could not be resolved yet (an
    /// `Option[T]` whose `T` is still unbound) but names an enum, a bare variant that `expr`
    /// evaluates to resolves to that enum.
    fn lower_with_variant_head(
        &mut self,
        expr: &Expr,
        expected: Option<&ResolvedTy>,
        formal: &TypeExpr,
    ) -> Result<LoweredVal, LowerError> {
        let head = match (&formal.kind, expected) {
            (TypeKind::Named { path, .. }, None) => {
                let name = path.last_ident();
                (matches!(name, "Option" | "Result") || self.index.enums.contains_key(name))
                    .then(|| name.to_owned())
            }
            _ => None,
        };
        let Some(head) = head else {
            return self.lower_expr(expr, expected);
        };
        let mut spans = Vec::new();
        value_spans(expr, &mut spans);
        let saved: Vec<_> = spans
            .iter()
            .map(|k| (*k, self.variant_heads.insert(*k, head.clone())))
            .collect();
        let result = self.lower_expr(expr, expected);
        for (k, old) in saved {
            match old {
                Some(v) => self.variant_heads.insert(k, v),
                None => self.variant_heads.remove(&k),
            };
        }
        result
    }

    /// The enum a bare `variant` at `expr` builds from an unresolved expected enum head.
    fn variant_head(
        &self,
        expr: &Expr,
        variant: &str,
        expected: Option<&ResolvedTy>,
    ) -> Option<String> {
        if expected.is_some() {
            return None;
        }
        let head = self.variant_heads.get(&(expr.span.start, expr.span.end))?;
        let declares = match head.as_str() {
            "Option" => matches!(variant, "Some" | "None"),
            "Result" => matches!(variant, "Ok" | "Err"),
            other => self
                .index
                .enums
                .get(other)
                .is_some_and(|e| e.variants.iter().any(|v| v.name == variant)),
        };
        declares.then(|| head.clone())
    }

    fn lower_expr(
        &mut self,
        expr: &Expr,
        expected: Option<&ResolvedTy>,
    ) -> Result<LoweredVal, LowerError> {
        let at = std::mem::replace(&mut self.regions.at, expr.span);
        let mut value = match self.lower_expr_inner(expr, expected) {
            Ok(value) => value,
            Err(e) => return Err(e.or_at(self.regions.file, expr.span)),
        };
        self.record_region(expr, &value)?;
        // Wherever a `dyn` is expected, a struct must become a fat pointer before it is stored.
        if let Some(ResolvedTy::DynSpec(spec)) = expected
            && matches!(value.ty(), ResolvedTy::Struct { .. })
        {
            value = self.coerce_to_dyn(value, spec, false)?;
            if let LoweredVal::AggregatePtr { ptr_local, .. } = &value {
                let id = self.regions.id(ptr_local);
                self.regions
                    .expressions
                    .insert((expr.span.start, expr.span.end), id);
            }
        }
        self.regions.at = at;
        if !self.terminated
            && let Some(ty) = expected
        {
            Self::check_type(ty, &value, self.regions.file, expr.span)?;
        }
        Ok(value)
    }

    fn check_type(
        ty: &ResolvedTy,
        value: &LoweredVal,
        file: usize,
        span: Span,
    ) -> Result<(), LowerError> {
        Self::validate_type(ty, &value.ty()).map_err(|e| e.or_at(file, span))
    }

    /// Whether a value of type `actual` can be stored where `ty` is expected. Reinterpreting any
    /// other value would read memory of the wrong shape.
    fn validate_type(ty: &ResolvedTy, actual: &ResolvedTy) -> Result<(), LowerError> {
        use ResolvedTy::{Int, Str, StrLit, Unit};
        let int = |k: &IntKind| *k != IntKind::Bool;
        let ok = match (ty, actual) {
            (Unit, _) | (Str, StrLit) => true,
            (Int(a), Int(b)) => a == b || int(a) && int(b),
            _ => ty == actual,
        };
        if ok {
            return Ok(());
        }
        Err(err(format!("expected `{ty}`, found `{actual}`")).code(LowerError::TYPE))
    }

    fn lower_expr_inner(
        &mut self,
        expr: &Expr,
        expected: Option<&ResolvedTy>,
    ) -> Result<LoweredVal, LowerError> {
        match &expr.kind {
            ExprKind::IntLit(raw) => {
                if let Some(ty) = expected
                    && ty.is_int128()
                {
                    return self.lower_i128_literal(raw, ty.clone());
                }
                let val_u128 = numeric::parse_u128_literal(raw)?;
                // The v0.1 slot API uses zero as its invalid-handle sentinel.
                if val_u128 == 0
                    && let Some(t @ ResolvedTy::PoolKey(PoolKind::Slot, _)) = expected
                {
                    let ptr = self.alloc_aggregate("null_handle", t)?;
                    for w in 0..self.index.word_count(t)? {
                        self.put_word(&ptr, w as i64, MirOperand::ConstI64(0));
                    }
                    return Ok(LoweredVal::AggregatePtr {
                        ptr_local: ptr,
                        ty: t.clone(),
                    });
                }
                if expected.is_none() && val_u128 > i64::MAX as u128 {
                    let ty = if val_u128 <= i128::MAX as u128 {
                        ResolvedTy::I128
                    } else {
                        ResolvedTy::U128
                    };
                    return self.lower_i128_const_val(val_u128, ty);
                }
                if val_u128 > u64::MAX as u128 {
                    return Err(err(format!("integer literal `{raw}` out of 64-bit range")));
                }
                let val = val_u128 as u64 as i64;
                let ty = match expected {
                    Some(ResolvedTy::Int(k)) if *k != IntKind::Bool => ResolvedTy::Int(*k),
                    _ => ResolvedTy::Int(IntKind::I64),
                };
                Ok(LoweredVal::Scalar {
                    op: MirOperand::ConstI64(val),
                    ty,
                })
            }
            ExprKind::FloatLit(raw) => {
                let cleaned = raw.replace('_', "");
                if expected == Some(&ResolvedTy::F32) {
                    let val = cleaned
                        .parse::<f32>()
                        .map_err(|_| err(format!("invalid f32 literal `{raw}`")))?;
                    return Ok(LoweredVal::Scalar {
                        op: MirOperand::f32_const(val),
                        ty: ResolvedTy::F32,
                    });
                }
                let val = cleaned
                    .parse::<f64>()
                    .map_err(|_| err(format!("invalid float literal `{raw}`")))?;
                Ok(LoweredVal::Scalar {
                    op: MirOperand::f64_const(val),
                    ty: ResolvedTy::F64,
                })
            }
            ExprKind::BoolLit(b) => Ok(LoweredVal::Scalar {
                op: MirOperand::ConstI64(if *b { 1 } else { 0 }),
                ty: ResolvedTy::Int(IntKind::Bool),
            }),
            ExprKind::StringLit(s) => {
                if matches!(expected, Some(ResolvedTy::Str | ResolvedTy::Bytes)) {
                    self.materialize_str_const(s)
                } else {
                    Ok(LoweredVal::StrConst(s.clone()))
                }
            }
            ExprKind::Grouped(inner) => self.lower_expr(inner, expected),
            ExprKind::Await(call) => self.lower_expr(call, expected),
            ExprKind::Block(blk) => self.lower_block(blk, expected),
            ExprKind::SelfRef => {
                let b = self
                    .vars
                    .get("self")
                    .cloned()
                    .ok_or_else(|| err("`self` referenced outside method"))?;
                Ok(self.read_var(&b))
            }
            ExprKind::Ident(name) => {
                if let Some(b) = self.vars.get(name).cloned() {
                    return Ok(self.read_var(&b));
                }
                // `Some`, `Ok` and `Err` take a payload, so bare they name a variant only
                // when a declared enum has a variant of that name.
                if let Some(ename) = self.variant_head(expr, name, expected) {
                    return self.construct_variant(&ename, name, &[], None);
                }
                let payload_builtin = matches!(name.as_str(), "Some" | "Ok" | "Err")
                    && !self.index.declares_variant(name, self.std_code);
                if name != "PoolFull"
                    && !payload_builtin
                    && let Some(ename) = self.index.variant_enum(name, expected, self.std_code)?
                {
                    return self.construct_variant(&ename, name, &[], expected);
                }
                if name == "PoolFull" {
                    return self.construct_variant("PoolFull", "PoolFull", &[], expected);
                }
                if let Some((cty, cexpr)) = self.index.consts.get(name).cloned() {
                    let rty = self.index.resolve_type(&cty, &self.subst)?;
                    return self.lower_expr(&cexpr, Some(&rty));
                }
                if self.closures.contains_key(name) || self.index.fns.contains_key(name) {
                    return Err(stored_function());
                }
                Err(err(format!("unknown identifier `{name}`")))
            }
            ExprKind::Path(path) => {
                let disp = path.owner_key().into_owned();
                match disp.as_str() {
                    "i8::MIN" => {
                        return Ok(LoweredVal::Scalar {
                            op: MirOperand::ConstI64(i8::MIN as i64),
                            ty: ResolvedTy::Int(IntKind::I8),
                        });
                    }
                    "i8::MAX" => {
                        return Ok(LoweredVal::Scalar {
                            op: MirOperand::ConstI64(i8::MAX as i64),
                            ty: ResolvedTy::Int(IntKind::I8),
                        });
                    }
                    "u8::MIN" => {
                        return Ok(LoweredVal::Scalar {
                            op: MirOperand::ConstI64(0),
                            ty: ResolvedTy::Int(IntKind::U8),
                        });
                    }
                    "u8::MAX" => {
                        return Ok(LoweredVal::Scalar {
                            op: MirOperand::ConstI64(u8::MAX as i64),
                            ty: ResolvedTy::Int(IntKind::U8),
                        });
                    }
                    "i16::MIN" => {
                        return Ok(LoweredVal::Scalar {
                            op: MirOperand::ConstI64(i16::MIN as i64),
                            ty: ResolvedTy::Int(IntKind::I16),
                        });
                    }
                    "i16::MAX" => {
                        return Ok(LoweredVal::Scalar {
                            op: MirOperand::ConstI64(i16::MAX as i64),
                            ty: ResolvedTy::Int(IntKind::I16),
                        });
                    }
                    "u16::MIN" => {
                        return Ok(LoweredVal::Scalar {
                            op: MirOperand::ConstI64(0),
                            ty: ResolvedTy::Int(IntKind::U16),
                        });
                    }
                    "u16::MAX" => {
                        return Ok(LoweredVal::Scalar {
                            op: MirOperand::ConstI64(u16::MAX as i64),
                            ty: ResolvedTy::Int(IntKind::U16),
                        });
                    }
                    "i32::MIN" => {
                        return Ok(LoweredVal::Scalar {
                            op: MirOperand::ConstI64(i32::MIN as i64),
                            ty: ResolvedTy::Int(IntKind::I32),
                        });
                    }
                    "i32::MAX" => {
                        return Ok(LoweredVal::Scalar {
                            op: MirOperand::ConstI64(i32::MAX as i64),
                            ty: ResolvedTy::Int(IntKind::I32),
                        });
                    }
                    "u32::MIN" => {
                        return Ok(LoweredVal::Scalar {
                            op: MirOperand::ConstI64(0),
                            ty: ResolvedTy::Int(IntKind::U32),
                        });
                    }
                    "u32::MAX" => {
                        return Ok(LoweredVal::Scalar {
                            op: MirOperand::ConstI64(u32::MAX as i64),
                            ty: ResolvedTy::Int(IntKind::U32),
                        });
                    }
                    "i64::MIN" => {
                        return Ok(LoweredVal::Scalar {
                            op: MirOperand::ConstI64(i64::MIN),
                            ty: ResolvedTy::Int(IntKind::I64),
                        });
                    }
                    "i64::MAX" => {
                        return Ok(LoweredVal::Scalar {
                            op: MirOperand::ConstI64(i64::MAX),
                            ty: ResolvedTy::Int(IntKind::I64),
                        });
                    }
                    "isize::MIN" => {
                        return Ok(LoweredVal::Scalar {
                            op: MirOperand::ConstI64(i64::MIN),
                            ty: ResolvedTy::Int(IntKind::Isize),
                        });
                    }
                    "isize::MAX" => {
                        return Ok(LoweredVal::Scalar {
                            op: MirOperand::ConstI64(i64::MAX),
                            ty: ResolvedTy::Int(IntKind::Isize),
                        });
                    }
                    "u64::MIN" => {
                        return Ok(LoweredVal::Scalar {
                            op: MirOperand::ConstI64(0),
                            ty: ResolvedTy::Int(IntKind::U64),
                        });
                    }
                    "u64::MAX" => {
                        return Ok(LoweredVal::Scalar {
                            op: MirOperand::ConstI64(u64::MAX as i64),
                            ty: ResolvedTy::Int(IntKind::U64),
                        });
                    }
                    "usize::MIN" => {
                        return Ok(LoweredVal::Scalar {
                            op: MirOperand::ConstI64(0),
                            ty: ResolvedTy::Int(IntKind::Usize),
                        });
                    }
                    "usize::MAX" => {
                        return Ok(LoweredVal::Scalar {
                            op: MirOperand::ConstI64(u64::MAX as i64),
                            ty: ResolvedTy::Int(IntKind::Usize),
                        });
                    }
                    "f32::MIN" => {
                        return Ok(LoweredVal::Scalar {
                            op: MirOperand::f32_const(f32::MIN),
                            ty: ResolvedTy::F32,
                        });
                    }
                    "f32::MAX" => {
                        return Ok(LoweredVal::Scalar {
                            op: MirOperand::f32_const(f32::MAX),
                            ty: ResolvedTy::F32,
                        });
                    }
                    "f64::MIN" => {
                        return Ok(LoweredVal::Scalar {
                            op: MirOperand::f64_const(f64::MIN),
                            ty: ResolvedTy::F64,
                        });
                    }
                    "f64::MAX" => {
                        return Ok(LoweredVal::Scalar {
                            op: MirOperand::f64_const(f64::MAX),
                            ty: ResolvedTy::F64,
                        });
                    }
                    "i128::MIN" => {
                        return self.lower_i128_const_val(i128::MIN as u128, ResolvedTy::I128);
                    }
                    "i128::MAX" => {
                        return self.lower_i128_const_val(i128::MAX as u128, ResolvedTy::I128);
                    }
                    "u128::MIN" => {
                        return self.lower_i128_const_val(0, ResolvedTy::U128);
                    }
                    "u128::MAX" => {
                        return self.lower_i128_const_val(u128::MAX, ResolvedTy::U128);
                    }
                    _ => {}
                }
                if let Some((cty, cexpr)) = self.index.consts.get(&disp).cloned() {
                    let rty = self.index.resolve_type(&cty, &self.subst)?;
                    return self.lower_expr(&cexpr, Some(&rty));
                }
                if path.segments.len() == 2 {
                    let enum_name = &path.segments[path.segments.len() - 2].name;
                    let var_name = &path.segments[path.segments.len() - 1].name;
                    return self.construct_variant(enum_name, var_name, &[], expected);
                }
                Err(err(format!("unsupported path `{disp}`")))
            }
            ExprKind::Tuple(elems) => {
                if elems.is_empty() {
                    return Ok(LoweredVal::Unit);
                }
                let expected_elems = match expected {
                    Some(ResolvedTy::Tuple(ts)) => Some(ts.as_slice()),
                    _ => None,
                };
                let mut vals = Vec::with_capacity(elems.len());
                let mut tys = Vec::with_capacity(elems.len());
                for (i, e) in elems.iter().enumerate() {
                    let mut ev = self.lower_expr(e, expected_elems.and_then(|ts| ts.get(i)))?;
                    if let LoweredVal::StrConst(text) = &ev {
                        ev = self.materialize_str_const(text)?;
                    }
                    tys.push(ev.ty());
                    vals.push(ev);
                }
                let tup_ty = ResolvedTy::Tuple(tys.clone());
                let ptr = self.alloc_aggregate("tup", &tup_ty)?;
                let mut off = 0u64;
                for (v, t) in vals.iter().zip(tys.iter()) {
                    self.store_val_into_words(v, &ptr, off)?;
                    off += self.index.word_count(t)?;
                }
                Ok(LoweredVal::AggregatePtr {
                    ptr_local: ptr,
                    ty: tup_ty,
                })
            }
            ExprKind::ArrayLit(elems) => {
                let expected_elem = match expected {
                    Some(ResolvedTy::Slice(et)) => Some(et.as_ref()),
                    _ => None,
                };
                let mut lowered = Vec::with_capacity(elems.len());
                let mut elem_ty = expected_elem
                    .cloned()
                    .unwrap_or(ResolvedTy::Int(IntKind::I64));
                for (i, e) in elems.iter().enumerate() {
                    // The first element fixes the type of the others.
                    let first = i == 0 && expected_elem.is_none();
                    let ev = self.lower_expr(e, (!first).then_some(&elem_ty))?;
                    if first {
                        elem_ty = match ev.ty() {
                            ResolvedTy::StrLit => ResolvedTy::Str,
                            ty => ty,
                        };
                    }
                    lowered.push(ev);
                }
                let packed = elem_ty == ResolvedTy::Int(IntKind::U8);
                let data_ptr = self.fresh_local("arr_data", MirType::PtrI64);
                if elems.is_empty() {
                    self.emit(MirStmt::ByteLiteral {
                        dst: data_ptr.clone(),
                        text: String::new(),
                    });
                } else {
                    self.emit(MirStmt::StackAllocWords {
                        dst: data_ptr.clone(),
                        words: (if packed {
                            elems.len().div_ceil(8) as u64
                        } else {
                            elems.len() as u64 * self.index.word_count(&elem_ty)?
                        })
                        .max(1),
                    });
                }
                for (i, ev) in lowered.iter().enumerate() {
                    if packed {
                        let LoweredVal::Scalar { op, .. } = ev else {
                            return Err(err("expected u8"));
                        };
                        self.emit(MirStmt::StoreU8 {
                            base: data_ptr.clone(),
                            idx: MirOperand::ConstI64(i as i64),
                            val: op.clone(),
                        });
                    } else {
                        self.store_val_into_words(
                            ev,
                            &data_ptr,
                            i as u64 * self.index.word_count(&elem_ty)?,
                        )?;
                    }
                }
                let sl_ty = ResolvedTy::Slice(Box::new(elem_ty));
                let sl_ptr = self.alloc_aggregate("arr_sl", &sl_ty)?;
                self.emit(MirStmt::StorePtr {
                    base: sl_ptr.clone(),
                    idx: MirOperand::ConstI64(0),
                    val: MirOperand::Local(data_ptr),
                });
                self.emit(MirStmt::StoreI64 {
                    base: sl_ptr.clone(),
                    idx: MirOperand::ConstI64(1),
                    val: MirOperand::ConstI64(elems.len() as i64),
                    bounds_proven: true,
                });
                Ok(LoweredVal::AggregatePtr {
                    ptr_local: sl_ptr,
                    ty: sl_ty,
                })
            }
            ExprKind::Bracket { target, items } => {
                let Some(BracketItem::Expr(idx_expr)) = items.first() else {
                    return Err(err("bracket expression requires index"));
                };
                let base = self.lower_expr(target, None)?;
                let (ptr_local, elem_ty) = match base {
                    LoweredVal::AggregatePtr {
                        ptr_local,
                        ty: ResolvedTy::Slice(elem_ty),
                    } => (ptr_local, *elem_ty),
                    LoweredVal::AggregatePtr {
                        ptr_local,
                        ty: ResolvedTy::Str | ResolvedTy::Bytes,
                    } => (ptr_local, ResolvedTy::Int(IntKind::U8)),
                    _ => {
                        return Err(err(
                            "indexing requires a `Slice[T]`, `Str`, or `Bytes` value",
                        ));
                    }
                };
                let iv = self.lower_expr(idx_expr, Some(&ResolvedTy::Int(IntKind::I64)))?;
                let LoweredVal::Scalar { op: idx_op, .. } = iv else {
                    return Err(err("slice index must be an integer"));
                };
                self.check_index(&ptr_local, &idx_op);
                let data_ptr = self.fresh_local("sl_ptr", MirType::PtrI64);
                self.emit(MirStmt::LoadPtr {
                    dst: data_ptr.clone(),
                    base: ptr_local,
                    idx: MirOperand::ConstI64(0),
                });
                if elem_ty.is_aggregate() {
                    let stride = self.index.word_count(&elem_ty)? as i64 * 8;
                    let off = self.math(MirBinOp::Mul, idx_op, MirOperand::ConstI64(stride));
                    let addr = self.ptr_offset(&data_ptr, off);
                    return self.load_val_from_words(&addr, 0, &elem_ty);
                }
                if elem_ty.is_f64() {
                    let dst = self.fresh_local("sl_f", MirType::F64);
                    self.emit(MirStmt::LoadF64 {
                        dst: dst.clone(),
                        base: data_ptr,
                        idx: idx_op,
                        bounds_proven: false,
                    });
                    Ok(LoweredVal::Scalar {
                        op: MirOperand::Local(dst),
                        ty: elem_ty.clone(),
                    })
                } else if elem_ty.is_f32() {
                    let bits = self.fresh_local("sl_f32b", MirType::I64);
                    self.load_indexed_int(&bits, &data_ptr, idx_op, false);
                    let dst = self.fresh_local("sl_f32", MirType::F32);
                    self.emit(MirStmt::BitcastI64ToF32 {
                        dst: dst.clone(),
                        val: MirOperand::Local(bits),
                    });
                    Ok(LoweredVal::Scalar {
                        op: MirOperand::Local(dst),
                        ty: ResolvedTy::F32,
                    })
                } else {
                    let dst = self.fresh_local("sl_v", MirType::I64);
                    self.load_indexed_int(
                        &dst,
                        &data_ptr,
                        idx_op,
                        elem_ty == ResolvedTy::Int(IntKind::U8),
                    );
                    Ok(LoweredVal::Scalar {
                        op: MirOperand::Local(dst),
                        ty: elem_ty.clone(),
                    })
                }
            }
            ExprKind::StructLit { path, fields } => {
                let sname = path.owner_key().into_owned();
                let decl = self
                    .index
                    .structs
                    .get(&sname)
                    .cloned()
                    .ok_or_else(|| err(format!("unknown struct `{sname}`")))?;

                let generics = decl.generics.iter().filter(|g| !g.is_effect);
                let mut bindings = BTreeMap::new();
                if let Some(ResolvedTy::Struct { name, type_args }) = expected
                    && name == &sname
                {
                    bindings.extend(
                        generics
                            .clone()
                            .zip(type_args)
                            .map(|(g, t)| (g.name.clone(), t.clone())),
                    );
                }
                // A literal can itself be a method receiver. Evaluate each initializer once,
                // in source order, even when the layout depends on the initialized values.
                let mut values = BTreeMap::new();
                for field in fields {
                    let formal = &decl
                        .fields
                        .iter()
                        .find(|f| f.name == field.name)
                        .ok_or_else(|| {
                            err(format!("unknown field `{}` in `{sname}`", field.name))
                                .code(LowerError::FIELD)
                        })?
                        .ty;
                    let expected = self.index.resolve_type(formal, &bindings).ok();
                    let mut value =
                        self.lower_with_variant_head(&field.value, expected.as_ref(), formal)?;
                    if let LoweredVal::StrConst(text) = &value {
                        value = self.materialize_str_const(text)?;
                    }
                    infer_type_arguments(
                        formal,
                        &value.ty(),
                        &decl.generics,
                        &mut bindings,
                        ResolvedTy::type_arguments,
                    )
                    .map_err(err)?;
                    if values.insert(&field.name, self.snapshot(value)?).is_some() {
                        return Err(err(format!(
                            "duplicate field `{}` in `{sname}`",
                            field.name
                        )));
                    }
                }
                let type_args: Vec<_> = generics
                    .map(|g| {
                        bindings
                            .remove(&g.name)
                            .ok_or_else(|| err(cannot_infer(&g.name)))
                    })
                    .collect::<Result<_, _>>()?;
                let layout = self.index.struct_fields(&sname, &type_args)?;
                let sty = ResolvedTy::Struct {
                    name: sname.clone(),
                    type_args,
                };
                let ptr = self.alloc_aggregate(&format!("st_{sname}"), &sty)?;
                for (fname, fty, off) in layout {
                    let value = values.get(&fname).ok_or_else(|| {
                        err(format!("missing field `{fname}` in `{sname}`")).code(LowerError::FIELD)
                    })?;
                    Self::validate_type(&fty, &value.ty())?;
                    self.store_val_into_words(value, &ptr, off)?;
                }
                Ok(LoweredVal::AggregatePtr {
                    ptr_local: ptr,
                    ty: sty,
                })
            }
            ExprKind::Field { target, name } => {
                let base = self.lower_expr(target, None)?;
                let LoweredVal::AggregatePtr { ptr_local, ty } = base else {
                    return Err(err(format!("cannot read field `.{name}` on non-aggregate")));
                };
                if name == "len"
                    && matches!(
                        ty,
                        ResolvedTy::Slice(_) | ResolvedTy::Str | ResolvedTy::Bytes
                    )
                {
                    let dst = self.fresh_local("sl_len", MirType::I64);
                    self.emit(MirStmt::LoadI64 {
                        dst: dst.clone(),
                        base: ptr_local,
                        idx: MirOperand::ConstI64(1),
                        bounds_proven: true,
                    });
                    return Ok(LoweredVal::Scalar {
                        op: MirOperand::Local(dst),
                        ty: ResolvedTy::Int(IntKind::I64),
                    });
                }
                let (off, fty) = self.field_offset_and_ty(&ty, name)?;
                self.load_val_from_words(&ptr_local, off, &fty)
            }
            ExprKind::Unary { op, expr: inner } => {
                if *op == UnaryOp::Neg
                    && let ExprKind::IntLit(raw) = &inner.kind
                    && matches!(
                        expected,
                        None | Some(ResolvedTy::Int(IntKind::I64 | IntKind::Isize))
                    )
                    && numeric::parse_u128_literal(raw).ok() == Some((i64::MAX as u128) + 1)
                {
                    let ty = expected.cloned().unwrap_or(ResolvedTy::Int(IntKind::I64));
                    return Ok(LoweredVal::Scalar {
                        op: MirOperand::ConstI64(i64::MIN),
                        ty,
                    });
                }
                let v = self.lower_expr(inner, expected)?;
                if v.ty().is_int128() {
                    return self.lower_i128_unary(*op, v);
                }
                let LoweredVal::Scalar { op: mop, ty } = v else {
                    return Err(err("unary operator requires scalar operand"));
                };
                match op {
                    UnaryOp::Neg => {
                        if ty.is_f64() {
                            let dst = self.fresh_local("fneg", MirType::F64);
                            let bits = self.fresh_local("bits", MirType::I64);
                            self.emit(MirStmt::BitcastF64ToI64 {
                                dst: bits.clone(),
                                val: mop,
                            });
                            let neg = self.math(
                                MirBinOp::BitXor,
                                MirOperand::Local(bits),
                                MirOperand::ConstI64(i64::MIN),
                            );
                            self.emit(MirStmt::BitcastI64ToF64 {
                                dst: dst.clone(),
                                val: neg,
                            });
                            Ok(LoweredVal::Scalar {
                                op: MirOperand::Local(dst),
                                ty: ResolvedTy::F64,
                            })
                        } else if ty.is_f32() {
                            let dst = self.fresh_local("f32neg", MirType::F32);
                            let bits = self.fresh_local("f32bits", MirType::I64);
                            self.emit(MirStmt::BitcastF32ToI64 {
                                dst: bits.clone(),
                                val: mop,
                            });
                            let neg = self.math(
                                MirBinOp::BitXor,
                                MirOperand::Local(bits),
                                MirOperand::ConstI64(0x8000_0000_u32 as i64),
                            );
                            self.emit(MirStmt::BitcastI64ToF32 {
                                dst: dst.clone(),
                                val: neg,
                            });
                            Ok(LoweredVal::Scalar {
                                op: MirOperand::Local(dst),
                                ty: ResolvedTy::F32,
                            })
                        } else {
                            let dst = self.fresh_local("neg", MirType::I64);
                            self.emit(MirStmt::BinOp {
                                dst: dst.clone(),
                                op: MirBinOp::Sub,
                                lhs: MirOperand::ConstI64(0),
                                rhs: mop,
                                nsw: false,
                            });
                            Ok(LoweredVal::Scalar {
                                op: MirOperand::Local(dst),
                                ty,
                            })
                        }
                    }
                    UnaryOp::Not => {
                        let dst = self.fresh_local("not", MirType::I64);
                        self.emit(MirStmt::Cmp {
                            dst: dst.clone(),
                            lhs: mop,
                            cmp: MirCmp::Eq,
                            rhs: MirOperand::ConstI64(0),
                        });
                        Ok(LoweredVal::Scalar {
                            op: MirOperand::Local(dst),
                            ty: ResolvedTy::Int(IntKind::Bool),
                        })
                    }
                    UnaryOp::BitNot => {
                        let ResolvedTy::Int(kind) = ty else {
                            return Err(err("bitwise `~` requires an integer operand"));
                        };
                        if kind == IntKind::Bool {
                            return Err(err("bitwise `~` requires an integer operand"));
                        }
                        let mask = kind.wrap_mask().unwrap_or(-1);
                        let dst = self.fresh_local("bnot", MirType::I64);
                        self.emit(MirStmt::BinOp {
                            dst: dst.clone(),
                            op: MirBinOp::BitXor,
                            lhs: mop,
                            rhs: MirOperand::ConstI64(mask),
                            nsw: false,
                        });
                        Ok(LoweredVal::Scalar {
                            op: MirOperand::Local(dst),
                            ty,
                        })
                    }
                }
            }
            ExprKind::Binary { op, lhs, rhs } => self.lower_binary(*op, lhs, rhs, expected),
            ExprKind::Cast { expr: inner, ty } => {
                let dst_ty = self.index.resolve_type(ty, &self.subst)?;
                let inner_hint = if (dst_ty.is_int128()
                    || matches!(dst_ty, ResolvedTy::Int(IntKind::U64 | IntKind::Usize)))
                    && matches!(
                        inner.kind,
                        ExprKind::IntLit(_)
                            | ExprKind::Unary {
                                op: UnaryOp::Neg,
                                ..
                            }
                    ) {
                    if matches!(inner.kind, ExprKind::IntLit(_))
                        || matches!(
                            &inner.kind,
                            ExprKind::Unary {
                                op: UnaryOp::Neg,
                                expr: e
                            } if matches!(e.kind, ExprKind::IntLit(_))
                        )
                    {
                        Some(&dst_ty)
                    } else {
                        None
                    }
                } else if dst_ty.is_f32()
                    && (matches!(inner.kind, ExprKind::FloatLit(_))
                        || matches!(
                            &inner.kind,
                            ExprKind::Unary {
                                op: UnaryOp::Neg,
                                expr: e
                            } if matches!(e.kind, ExprKind::FloatLit(_))
                        ))
                {
                    Some(&dst_ty)
                } else {
                    None
                };
                let v = self.lower_expr(inner, inner_hint)?;
                let src_ty = v.ty();
                if src_ty.is_int128() || dst_ty.is_int128() {
                    return self.lower_i128_cast(v, dst_ty);
                }
                let LoweredVal::Scalar { op: mop, .. } = v else {
                    return Err(err("cast requires scalar operand"));
                };
                if src_ty == dst_ty {
                    return Ok(LoweredVal::Scalar {
                        op: mop,
                        ty: dst_ty,
                    });
                }
                if src_ty.is_f32() && dst_ty.is_f64() {
                    let dst = self.fresh_local("f32_f64", MirType::F64);
                    self.emit(MirStmt::F32ToF64 {
                        dst: dst.clone(),
                        val: mop,
                    });
                    Ok(LoweredVal::Scalar {
                        op: MirOperand::Local(dst),
                        ty: ResolvedTy::F64,
                    })
                } else if src_ty.is_f64() && dst_ty.is_f32() {
                    let dst = self.fresh_local("f64_f32", MirType::F32);
                    self.emit(MirStmt::F64ToF32 {
                        dst: dst.clone(),
                        val: mop,
                    });
                    Ok(LoweredVal::Scalar {
                        op: MirOperand::Local(dst),
                        ty: ResolvedTy::F32,
                    })
                } else if src_ty.is_f32() {
                    let dst = self.fresh_local("f32_i", MirType::I64);
                    if matches!(dst_ty, ResolvedTy::Int(IntKind::U64 | IntKind::Usize)) {
                        self.emit(MirStmt::F32ToUInt {
                            dst: dst.clone(),
                            val: mop,
                        });
                    } else {
                        self.emit(MirStmt::F32ToInt {
                            dst: dst.clone(),
                            val: mop,
                        });
                    }
                    let mut out = MirOperand::Local(dst);
                    if let Some(mask) = dst_ty.int_kind().and_then(IntKind::wrap_mask) {
                        out = self.math(MirBinOp::BitAnd, out, MirOperand::ConstI64(mask));
                    }
                    Ok(LoweredVal::Scalar {
                        op: out,
                        ty: dst_ty,
                    })
                } else if src_ty.is_f64() {
                    let dst = self.fresh_local("f2i_cast", MirType::I64);
                    if matches!(dst_ty, ResolvedTy::Int(IntKind::U64 | IntKind::Usize)) {
                        self.emit(MirStmt::F64ToUInt {
                            dst: dst.clone(),
                            val: mop,
                        });
                    } else {
                        self.emit(MirStmt::F64ToInt {
                            dst: dst.clone(),
                            val: mop,
                        });
                    }
                    let mut out = MirOperand::Local(dst);
                    if let Some(mask) = dst_ty.int_kind().and_then(IntKind::wrap_mask) {
                        out = self.math(MirBinOp::BitAnd, out, MirOperand::ConstI64(mask));
                    }
                    Ok(LoweredVal::Scalar {
                        op: out,
                        ty: dst_ty,
                    })
                } else if dst_ty.is_f32() {
                    let dst = self.fresh_local("i2f32", MirType::F32);
                    if matches!(src_ty, ResolvedTy::Int(IntKind::U64 | IntKind::Usize)) {
                        self.emit(MirStmt::UIntToF32 {
                            dst: dst.clone(),
                            val: mop,
                        });
                    } else {
                        self.emit(MirStmt::IntToF32 {
                            dst: dst.clone(),
                            val: mop,
                        });
                    }
                    Ok(LoweredVal::Scalar {
                        op: MirOperand::Local(dst),
                        ty: ResolvedTy::F32,
                    })
                } else if dst_ty.is_f64() {
                    let dst = self.fresh_local("i2f_cast", MirType::F64);
                    if matches!(src_ty, ResolvedTy::Int(IntKind::U64 | IntKind::Usize)) {
                        self.emit(MirStmt::UIntToF64 {
                            dst: dst.clone(),
                            val: mop,
                        });
                    } else {
                        self.emit(MirStmt::IntToF64 {
                            dst: dst.clone(),
                            val: mop,
                        });
                    }
                    Ok(LoweredVal::Scalar {
                        op: MirOperand::Local(dst),
                        ty: ResolvedTy::F64,
                    })
                } else if let Some(mask) = dst_ty.int_kind().and_then(IntKind::wrap_mask) {
                    let dst = self.fresh_local("mask_cast", MirType::I64);
                    self.emit(MirStmt::BinOp {
                        dst: dst.clone(),
                        op: MirBinOp::BitAnd,
                        lhs: mop,
                        rhs: MirOperand::ConstI64(mask),
                        nsw: false,
                    });
                    Ok(LoweredVal::Scalar {
                        op: MirOperand::Local(dst),
                        ty: dst_ty,
                    })
                } else {
                    Ok(LoweredVal::Scalar {
                        op: mop,
                        ty: dst_ty,
                    })
                }
            }
            ExprKind::If {
                cond,
                then_branch,
                else_branch,
            } => self.lower_if(cond, then_branch, else_branch.as_deref(), expected),
            ExprKind::Match { scrutinee, arms } => self.lower_match(scrutinee, arms, expected),
            ExprKind::While { cond, body, .. } => {
                self.lower_while(cond, body)?;
                Ok(LoweredVal::Unit)
            }
            ExprKind::For {
                var, iter, body, ..
            } => {
                self.lower_for(var, iter, body)?;
                Ok(LoweredVal::Unit)
            }
            ExprKind::Break => {
                let (_, break_bb, depth) = self
                    .loop_stack
                    .last()
                    .cloned()
                    .ok_or_else(|| err("`break` outside loop"))?;
                self.drop_scopes_from(depth);
                self.terminate(MirTerminator::Jump(break_bb));
                Ok(LoweredVal::Unit)
            }
            ExprKind::Continue => {
                let (cont_bb, _, depth) = self
                    .loop_stack
                    .last()
                    .cloned()
                    .ok_or_else(|| err("`continue` outside loop"))?;
                self.drop_scopes_from(depth);
                self.terminate(MirTerminator::Jump(cont_bb));
                Ok(LoweredVal::Unit)
            }
            ExprKind::Return(opt) => {
                let val = if let Some(e) = opt {
                    let rty = self.ret_ty.clone();
                    self.lower_expr(e, Some(&rty))?
                } else {
                    LoweredVal::Unit
                };
                self.emit_return_val(val)?;
                Ok(LoweredVal::Unit)
            }
            ExprKind::AsyncScope {
                pool_expr,
                scope_var,
                body,
            } => self.lower_scope(pool_expr, scope_var, body, expected),
            ExprKind::Try(inner) => self.lower_try(inner),
            ExprKind::Call { callee, args } => {
                if let ExprKind::Ident(n) = &callee.kind
                    && !self.vars.contains_key(n)
                    && !self.closures.contains_key(n)
                    && let Some(ename) = self.variant_head(expr, n, expected)
                {
                    return self.construct_variant(&ename, n, args, None);
                }
                self.lower_call(callee, args, expected)
            }
            ExprKind::Closure { .. } => Err(stored_function()),
            _ => Err(err("this expression can't be used here")),
        }
    }

    fn lower_binary(
        &mut self,
        op: BinOp,
        lhs: &Expr,
        rhs: &Expr,
        expected: Option<&ResolvedTy>,
    ) -> Result<LoweredVal, LowerError> {
        // Short-circuit `&&` and `||`
        if matches!(op, BinOp::And | BinOp::Or) {
            let res_loc = self.fresh_local("logic", MirType::I64);
            let lval = self.lower_expr(lhs, Some(&ResolvedTy::Int(IntKind::Bool)))?;
            let LoweredVal::Scalar { op: lop, .. } = lval else {
                return Err(err("logical operator requires bool operand"));
            };
            let rhs_bb = self.fresh_bb("logic_rhs");
            let short_bb = self.fresh_bb("logic_short");
            let join_bb = self.fresh_bb("logic_join");

            if op == BinOp::And {
                self.terminate(MirTerminator::BranchCmp {
                    lhs: lop,
                    cmp: MirCmp::Ne,
                    rhs: MirOperand::ConstI64(0),
                    then_bb: rhs_bb.clone(),
                    else_bb: short_bb.clone(),
                });
            } else {
                self.terminate(MirTerminator::BranchCmp {
                    lhs: lop,
                    cmp: MirCmp::Ne,
                    rhs: MirOperand::ConstI64(0),
                    then_bb: short_bb.clone(),
                    else_bb: rhs_bb.clone(),
                });
            }

            self.start_block(short_bb);
            self.emit(MirStmt::Assign {
                dst: res_loc.clone(),
                val: MirOperand::ConstI64(if op == BinOp::And { 0 } else { 1 }),
            });
            self.terminate(MirTerminator::Jump(join_bb.clone()));

            self.start_block(rhs_bb);
            let rval = self.lower_expr(rhs, Some(&ResolvedTy::Int(IntKind::Bool)))?;
            let LoweredVal::Scalar { op: rop, .. } = rval else {
                return Err(err("logical operator requires bool operand"));
            };
            let norm = self.fresh_local("b", MirType::I64);
            self.emit(MirStmt::Cmp {
                dst: norm.clone(),
                lhs: rop,
                cmp: MirCmp::Ne,
                rhs: MirOperand::ConstI64(0),
            });
            self.emit(MirStmt::Assign {
                dst: res_loc.clone(),
                val: MirOperand::Local(norm),
            });
            self.terminate(MirTerminator::Jump(join_bb.clone()));

            self.start_block(join_bb);
            return Ok(LoweredVal::Scalar {
                op: MirOperand::Local(res_loc),
                ty: ResolvedTy::Int(IntKind::Bool),
            });
        }

        let mut lhs_expected = if binop_to_cmp(op).is_some() {
            None
        } else if matches!(op, BinOp::AddChk | BinOp::SubChk | BinOp::MulChk) {
            match expected {
                Some(ResolvedTy::Enum { name, type_args })
                    if name == "Option" && type_args.len() == 1 =>
                {
                    Some(type_args[0].clone())
                }
                _ => None,
            }
        } else {
            expected.cloned()
        };
        if lhs_expected.is_none() && Self::is_numeric_lit(lhs) {
            lhs_expected = self.argument_type(rhs);
        }
        let lv = self.lower_expr(lhs, lhs_expected.as_ref())?;
        let lhs_ty = lv.ty();
        let byte_comparison = matches!(op, BinOp::Eq | BinOp::Ne)
            && matches!(
                lhs_ty,
                ResolvedTy::Str | ResolvedTy::Bytes | ResolvedTy::StrLit
            );
        let rhs_hint =
            if byte_comparison || (lhs_ty.is_int128() && matches!(op, BinOp::Shl | BinOp::Shr)) {
                None
            } else {
                Some(&lhs_ty)
            };
        let rv = self.lower_expr(rhs, rhs_hint)?;

        // Comparisons (including `Str` / `Bytes` byte-for-byte equality!)
        if let Some(cmp) = binop_to_cmp(op) {
            if matches!(op, BinOp::Eq | BinOp::Ne)
                && (matches!(
                    lv,
                    LoweredVal::StrConst(_)
                        | LoweredVal::AggregatePtr {
                            ty: ResolvedTy::Str | ResolvedTy::Bytes,
                            ..
                        }
                ) || matches!(
                    rv,
                    LoweredVal::StrConst(_)
                        | LoweredVal::AggregatePtr {
                            ty: ResolvedTy::Str | ResolvedTy::Bytes,
                            ..
                        }
                ))
            {
                let eq_val = self.lower_bytes_eq(lv, rv)?;
                if op == BinOp::Eq {
                    return Ok(eq_val);
                }
                let LoweredVal::Scalar { op: eq_op, .. } = eq_val else {
                    unreachable!()
                };
                let ne_dst = self.fresh_local("bytes_ne", MirType::I64);
                self.emit(MirStmt::Cmp {
                    dst: ne_dst.clone(),
                    lhs: eq_op,
                    cmp: MirCmp::Eq,
                    rhs: MirOperand::ConstI64(0),
                });
                return Ok(LoweredVal::Scalar {
                    op: MirOperand::Local(ne_dst),
                    ty: ResolvedTy::Int(IntKind::Bool),
                });
            }
            if matches!(op, BinOp::Eq | BinOp::Ne)
                && let (
                    LoweredVal::AggregatePtr {
                        ptr_local: lp,
                        ty:
                            ResolvedTy::Enum {
                                name: ln,
                                type_args: lta,
                            },
                    },
                    LoweredVal::AggregatePtr {
                        ptr_local: rp,
                        ty:
                            ResolvedTy::Enum {
                                name: rn,
                                type_args: rta,
                            },
                    },
                ) = (&lv, &rv)
                && ln == rn
                && lta == rta
                && self
                    .index
                    .enum_variants(ln, lta)
                    .is_ok_and(|vs| vs.iter().all(|(_, _, fs)| fs.is_empty()))
            {
                let lt = self.fresh_local("etag_l", MirType::I64);
                self.emit(MirStmt::LoadI64 {
                    dst: lt.clone(),
                    base: lp.clone(),
                    idx: MirOperand::ConstI64(0),
                    bounds_proven: true,
                });
                let rt = self.fresh_local("etag_r", MirType::I64);
                self.emit(MirStmt::LoadI64 {
                    dst: rt.clone(),
                    base: rp.clone(),
                    idx: MirOperand::ConstI64(0),
                    bounds_proven: true,
                });
                let dst = self.fresh_local("ecmp", MirType::I64);
                self.emit(MirStmt::Cmp {
                    dst: dst.clone(),
                    lhs: MirOperand::Local(lt),
                    cmp,
                    rhs: MirOperand::Local(rt),
                });
                return Ok(LoweredVal::Scalar {
                    op: MirOperand::Local(dst),
                    ty: ResolvedTy::Int(IntKind::Bool),
                });
            }
            if lv.ty().is_int128() {
                return self.lower_i128_cmp(cmp, &lv, &rv);
            }
            let (LoweredVal::Scalar { op: lop, ty: lty }, LoweredVal::Scalar { op: rop, .. }) =
                (lv, rv)
            else {
                return Err(err("comparison requires scalar operands"));
            };
            let dst = self.fresh_local("cmp", MirType::I64);
            if lty.is_f64() {
                self.emit(MirStmt::FCmp {
                    dst: dst.clone(),
                    lhs: lop,
                    cmp,
                    rhs: rop,
                });
            } else if lty.is_f32() {
                self.emit(MirStmt::F32Cmp {
                    dst: dst.clone(),
                    lhs: lop,
                    cmp,
                    rhs: rop,
                });
            } else {
                let (lop, rop) = if matches!(lty, ResolvedTy::Int(IntKind::U64 | IntKind::Usize))
                    && !matches!(op, BinOp::Eq | BinOp::Ne)
                {
                    (
                        self.math(MirBinOp::BitXor, lop, MirOperand::ConstI64(i64::MIN)),
                        self.math(MirBinOp::BitXor, rop, MirOperand::ConstI64(i64::MIN)),
                    )
                } else {
                    (lop, rop)
                };
                self.emit(MirStmt::Cmp {
                    dst: dst.clone(),
                    lhs: lop,
                    cmp,
                    rhs: rop,
                });
            }
            return Ok(LoweredVal::Scalar {
                op: MirOperand::Local(dst),
                ty: ResolvedTy::Int(IntKind::Bool),
            });
        }

        self.lower_arith_op(op, lv, rv)
    }

    fn is_numeric_lit(expr: &Expr) -> bool {
        match &expr.kind {
            ExprKind::IntLit(_) | ExprKind::FloatLit(_) => true,
            ExprKind::Grouped(inner) => Self::is_numeric_lit(inner),
            ExprKind::Unary {
                op: UnaryOp::Neg,
                expr: inner,
            } => Self::is_numeric_lit(inner),
            _ => false,
        }
    }

    fn lower_arith_op(
        &mut self,
        op: BinOp,
        lv: LoweredVal,
        rv: LoweredVal,
    ) -> Result<LoweredVal, LowerError> {
        if lv.ty().is_int128() || rv.ty().is_int128() {
            return self.lower_i128_arith(op, lv, rv);
        }
        let (LoweredVal::Scalar { op: lop, ty: lty }, LoweredVal::Scalar { op: rop, ty: rty }) =
            (lv, rv)
        else {
            return Err(err("arithmetic operator requires scalar operands"));
        };

        if lty.is_f64() || rty.is_f64() {
            let mop = match op {
                BinOp::Add => MirBinOp::Add,
                BinOp::Sub => MirBinOp::Sub,
                BinOp::Mul => MirBinOp::Mul,
                BinOp::Div => MirBinOp::Div,
                _ => return Err(err(format!("unsupported f64 binary op `{op:?}`"))),
            };
            let dst = self.fresh_local("fop", MirType::F64);
            self.emit(MirStmt::FBinOp {
                dst: dst.clone(),
                op: mop,
                lhs: lop,
                rhs: rop,
            });
            return Ok(LoweredVal::Scalar {
                op: MirOperand::Local(dst),
                ty: ResolvedTy::F64,
            });
        }

        if lty.is_f32() || rty.is_f32() {
            let mop = match op {
                BinOp::Add => MirBinOp::Add,
                BinOp::Sub => MirBinOp::Sub,
                BinOp::Mul => MirBinOp::Mul,
                BinOp::Div => MirBinOp::Div,
                _ => return Err(err(format!("unsupported f32 binary op `{op:?}`"))),
            };
            let dst = self.fresh_local("f32op", MirType::F32);
            self.emit(MirStmt::F32BinOp {
                dst: dst.clone(),
                op: mop,
                lhs: lop,
                rhs: rop,
            });
            return Ok(LoweredVal::Scalar {
                op: MirOperand::Local(dst),
                ty: ResolvedTy::F32,
            });
        }

        let kind = lty.int_kind().unwrap_or(IntKind::I64);
        match op {
            BinOp::Add
            | BinOp::Sub
            | BinOp::Mul
            | BinOp::Div
            | BinOp::Rem
            | BinOp::Shl
            | BinOp::Shr
            | BinOp::BitAnd
            | BinOp::BitOr
            | BinOp::BitXor => {
                if matches!(op, BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor)
                    && (kind == IntKind::Bool || rty == ResolvedTy::Int(IntKind::Bool))
                {
                    return Err(err("bitwise operator requires integer operands"));
                }
                let mop = match op {
                    BinOp::Add => MirBinOp::Add,
                    BinOp::Sub => MirBinOp::Sub,
                    BinOp::Mul => MirBinOp::Mul,
                    BinOp::Div if matches!(kind, IntKind::U64 | IntKind::Usize) => MirBinOp::UDiv,
                    BinOp::Rem if matches!(kind, IntKind::U64 | IntKind::Usize) => MirBinOp::URem,
                    BinOp::Shr if matches!(kind, IntKind::U64 | IntKind::Usize) => MirBinOp::UShr,
                    BinOp::Div => MirBinOp::Div,
                    BinOp::Rem => MirBinOp::Rem,
                    BinOp::Shl => MirBinOp::Shl,
                    BinOp::Shr => MirBinOp::Shr,
                    BinOp::BitAnd => MirBinOp::BitAnd,
                    BinOp::BitOr => MirBinOp::BitOr,
                    BinOp::BitXor => MirBinOp::BitXor,
                    _ => unreachable!(),
                };
                let dst = self.fresh_local("iop", MirType::I64);
                self.emit(MirStmt::BinOp {
                    dst: dst.clone(),
                    op: mop,
                    lhs: lop,
                    rhs: rop,
                    nsw: false,
                });
                Ok(LoweredVal::Scalar {
                    op: MirOperand::Local(dst),
                    ty: lty,
                })
            }
            BinOp::AddWrap | BinOp::SubWrap | BinOp::MulWrap => {
                let mop = match op {
                    BinOp::AddWrap => MirBinOp::Add,
                    BinOp::SubWrap => MirBinOp::Sub,
                    BinOp::MulWrap => MirBinOp::Mul,
                    _ => unreachable!(),
                };
                let raw = self.fresh_local("wrap_raw", MirType::I64);
                self.emit(MirStmt::BinOp {
                    dst: raw.clone(),
                    op: mop,
                    lhs: lop,
                    rhs: rop,
                    nsw: false,
                });
                if let Some(mask) = kind.wrap_mask() {
                    let masked = self.fresh_local("wrap", MirType::I64);
                    self.emit(MirStmt::BinOp {
                        dst: masked.clone(),
                        op: MirBinOp::BitAnd,
                        lhs: MirOperand::Local(raw),
                        rhs: MirOperand::ConstI64(mask),
                        nsw: false,
                    });
                    Ok(LoweredVal::Scalar {
                        op: MirOperand::Local(masked),
                        ty: lty,
                    })
                } else {
                    Ok(LoweredVal::Scalar {
                        op: MirOperand::Local(raw),
                        ty: lty,
                    })
                }
            }
            BinOp::AddSat | BinOp::SubSat | BinOp::MulSat => {
                let mop = match op {
                    BinOp::AddSat => MirBinOp::Add,
                    BinOp::SubSat => MirBinOp::Sub,
                    BinOp::MulSat => MirBinOp::Mul,
                    _ => unreachable!(),
                };
                let (lo, hi) = kind.bounds();
                let raw = self.fresh_local("sat_raw", MirType::I64);
                self.emit(MirStmt::BinOp {
                    dst: raw.clone(),
                    op: mop,
                    lhs: lop,
                    rhs: rop,
                    nsw: false,
                });
                let res = self.fresh_local("sat", MirType::I64);
                let hi_bb = self.fresh_bb("sat_hi");
                let chk_lo_bb = self.fresh_bb("sat_chk_lo");
                let lo_bb = self.fresh_bb("sat_lo");
                let ok_bb = self.fresh_bb("sat_ok");
                let join_bb = self.fresh_bb("sat_join");

                self.terminate(MirTerminator::BranchCmp {
                    lhs: MirOperand::Local(raw.clone()),
                    cmp: MirCmp::Gt,
                    rhs: MirOperand::ConstI64(hi),
                    then_bb: hi_bb.clone(),
                    else_bb: chk_lo_bb.clone(),
                });
                self.start_block(hi_bb);
                self.emit(MirStmt::Assign {
                    dst: res.clone(),
                    val: MirOperand::ConstI64(hi),
                });
                self.terminate(MirTerminator::Jump(join_bb.clone()));

                self.start_block(chk_lo_bb);
                self.terminate(MirTerminator::BranchCmp {
                    lhs: MirOperand::Local(raw.clone()),
                    cmp: MirCmp::Lt,
                    rhs: MirOperand::ConstI64(lo),
                    then_bb: lo_bb.clone(),
                    else_bb: ok_bb.clone(),
                });
                self.start_block(lo_bb);
                self.emit(MirStmt::Assign {
                    dst: res.clone(),
                    val: MirOperand::ConstI64(lo),
                });
                self.terminate(MirTerminator::Jump(join_bb.clone()));

                self.start_block(ok_bb);
                self.emit(MirStmt::Assign {
                    dst: res.clone(),
                    val: MirOperand::Local(raw),
                });
                self.terminate(MirTerminator::Jump(join_bb.clone()));

                self.start_block(join_bb);
                Ok(LoweredVal::Scalar {
                    op: MirOperand::Local(res),
                    ty: lty,
                })
            }
            BinOp::AddChk | BinOp::SubChk | BinOp::MulChk => {
                // Produces `Option[T]` (tag=1 Some(val) if within type bounds, tag=0 None otherwise)
                let mop = match op {
                    BinOp::AddChk => MirBinOp::Add,
                    BinOp::SubChk => MirBinOp::Sub,
                    BinOp::MulChk => MirBinOp::Mul,
                    _ => unreachable!(),
                };
                let (lo, hi) = kind.bounds();
                let raw = self.fresh_local("chk_raw", MirType::I64);
                self.emit(MirStmt::BinOp {
                    dst: raw.clone(),
                    op: mop,
                    lhs: lop,
                    rhs: rop,
                    nsw: false,
                });
                let opt_ty = ResolvedTy::Enum {
                    name: "Option".into(),
                    type_args: vec![lty.clone()],
                };
                let ptr = self.alloc_aggregate("chk_opt", &opt_ty)?;
                let chk_hi_bb = self.fresh_bb("chk_hi");
                let some_bb = self.fresh_bb("chk_some");
                let none_bb = self.fresh_bb("chk_none");
                let join_bb = self.fresh_bb("chk_join");

                self.terminate(MirTerminator::BranchCmp {
                    lhs: MirOperand::Local(raw.clone()),
                    cmp: MirCmp::Ge,
                    rhs: MirOperand::ConstI64(lo),
                    then_bb: chk_hi_bb.clone(),
                    else_bb: none_bb.clone(),
                });
                self.start_block(chk_hi_bb);
                self.terminate(MirTerminator::BranchCmp {
                    lhs: MirOperand::Local(raw.clone()),
                    cmp: MirCmp::Le,
                    rhs: MirOperand::ConstI64(hi),
                    then_bb: some_bb.clone(),
                    else_bb: none_bb.clone(),
                });

                self.start_block(some_bb);
                self.emit(MirStmt::StoreI64 {
                    base: ptr.clone(),
                    idx: MirOperand::ConstI64(0),
                    val: MirOperand::ConstI64(1),
                    bounds_proven: true,
                });
                self.emit(MirStmt::StoreI64 {
                    base: ptr.clone(),
                    idx: MirOperand::ConstI64(1),
                    val: MirOperand::Local(raw),
                    bounds_proven: true,
                });
                self.terminate(MirTerminator::Jump(join_bb.clone()));

                self.start_block(none_bb);
                self.emit(MirStmt::StoreI64 {
                    base: ptr.clone(),
                    idx: MirOperand::ConstI64(0),
                    val: MirOperand::ConstI64(0),
                    bounds_proven: true,
                });
                self.emit(MirStmt::StoreI64 {
                    base: ptr.clone(),
                    idx: MirOperand::ConstI64(1),
                    val: MirOperand::ConstI64(0),
                    bounds_proven: true,
                });
                self.terminate(MirTerminator::Jump(join_bb.clone()));

                self.start_block(join_bb);
                Ok(LoweredVal::AggregatePtr {
                    ptr_local: ptr,
                    ty: opt_ty,
                })
            }
            _ => Err(err(format!("unsupported binary op `{op:?}`"))),
        }
    }

    fn lower_if(
        &mut self,
        cond: &Expr,
        then_branch: &Block,
        else_branch: Option<&Expr>,
        expected: Option<&ResolvedTy>,
    ) -> Result<LoweredVal, LowerError> {
        let cval = self.lower_expr(cond, Some(&ResolvedTy::Int(IntKind::Bool)))?;
        let LoweredVal::Scalar { op: cop, .. } = cval else {
            return Err(err("`if` condition must be scalar/bool"));
        };
        let then_bb = self.fresh_bb("if_then");
        let else_bb = self.fresh_bb("if_else");
        let join_bb = self.fresh_bb("if_join");

        self.terminate(MirTerminator::BranchCmp {
            lhs: cop,
            cmp: MirCmp::Ne,
            rhs: MirOperand::ConstI64(0),
            then_bb: then_bb.clone(),
            else_bb: else_bb.clone(),
        });

        // Lower `then`
        self.start_block(then_bb);
        let t_val = self.lower_block(then_branch, expected)?;
        let t_val = if let LoweredVal::StrConst(ref text) = t_val {
            self.materialize_str_const(text)?
        } else {
            t_val
        };
        let t_term = self.terminated;
        let t_end_bb = self.cur_label.clone();

        // Determine result storage from then branch (or expected type)
        let res_ty = if else_branch.is_none() {
            ResolvedTy::Unit
        } else if !t_term && t_val.ty() != ResolvedTy::Unit {
            t_val.ty()
        } else {
            expected.cloned().unwrap_or(ResolvedTy::Unit)
        };

        let mut agg_res_ptr: Option<String> = None;
        let mut scalar_res_loc: Option<String> = None;

        if res_ty.is_aggregate() {
            // Allocate in entry-equivalent flow by creating stack slot local
            let words = self.index.word_count(&res_ty)?;
            let ptr = self.fresh_local("if_agg", MirType::PtrI64);
            // Inject StackAllocWords at start of entry block so it dominates both branches!
            self.inject_entry_stmt(MirStmt::StackAllocWords {
                dst: ptr.clone(),
                words: words.max(1),
            });
            if !t_term {
                self.store_val_into_words(&t_val, &ptr, 0)?;
                self.terminate(MirTerminator::Jump(join_bb.clone()));
            }
            agg_res_ptr = Some(ptr);
        } else if res_ty != ResolvedTy::Unit {
            let loc = self.fresh_local("if_res", res_ty.scalar_mir_type());
            if !t_term {
                if let LoweredVal::Scalar { op, .. } = t_val {
                    self.emit(MirStmt::Assign {
                        dst: loc.clone(),
                        val: op,
                    });
                }
                self.terminate(MirTerminator::Jump(join_bb.clone()));
            }
            scalar_res_loc = Some(loc);
        } else if !t_term {
            self.terminate(MirTerminator::Jump(join_bb.clone()));
        }
        let _ = t_end_bb;

        // Lower `else`
        self.start_block(else_bb);
        if let Some(el) = else_branch {
            let e_val = self.lower_expr(
                el,
                if res_ty != ResolvedTy::Unit {
                    Some(&res_ty)
                } else {
                    expected
                },
            )?;
            let e_val = if let LoweredVal::StrConst(ref text) = e_val {
                self.materialize_str_const(text)?
            } else {
                e_val
            };
            if !self.terminated {
                Self::validate_type(&res_ty, &e_val.ty())?;
                // If `then` diverged (e.g. `return`), upgrade result type from `else`!
                let eff_ty = if res_ty == ResolvedTy::Unit && e_val.ty() != ResolvedTy::Unit {
                    e_val.ty()
                } else {
                    res_ty.clone()
                };
                if let Some(ref ptr) = agg_res_ptr {
                    self.store_val_into_words(&e_val, ptr, 0)?;
                } else if let Some(ref loc) = scalar_res_loc {
                    if let LoweredVal::Scalar { op, .. } = e_val {
                        self.emit(MirStmt::Assign {
                            dst: loc.clone(),
                            val: op,
                        });
                    }
                } else if eff_ty.is_aggregate() {
                    let words = self.index.word_count(&eff_ty)?;
                    let ptr = self.fresh_local("if_agg", MirType::PtrI64);
                    self.inject_entry_stmt(MirStmt::StackAllocWords {
                        dst: ptr.clone(),
                        words: words.max(1),
                    });
                    self.store_val_into_words(&e_val, &ptr, 0)?;
                    agg_res_ptr = Some(ptr);
                } else if eff_ty != ResolvedTy::Unit
                    && let LoweredVal::Scalar { op, .. } = e_val
                {
                    let loc = self.fresh_local("if_res", eff_ty.scalar_mir_type());
                    self.emit(MirStmt::Assign {
                        dst: loc.clone(),
                        val: op,
                    });
                    scalar_res_loc = Some(loc);
                }
                self.terminate(MirTerminator::Jump(join_bb.clone()));
            }
        } else {
            self.terminate(MirTerminator::Jump(join_bb.clone()));
        }

        let e_term = self.terminated
            && self
                .blocks
                .last()
                .is_none_or(|b| !matches!(&b.term, MirTerminator::Jump(t) if t == &join_bb));
        if t_term && e_term {
            // Both branches returned/jumped away
            return Ok(LoweredVal::Unit);
        }

        self.start_block(join_bb);
        if let Some(ptr) = agg_res_ptr {
            Ok(LoweredVal::AggregatePtr {
                ptr_local: ptr,
                ty: res_ty,
            })
        } else if let Some(loc) = scalar_res_loc {
            let final_ty = if res_ty == ResolvedTy::Unit {
                expected.cloned().unwrap_or(ResolvedTy::Int(IntKind::I64))
            } else {
                res_ty
            };
            Ok(LoweredVal::Scalar {
                op: MirOperand::Local(loc),
                ty: final_ty,
            })
        } else {
            Ok(LoweredVal::Unit)
        }
    }

    fn inject_entry_stmt(&mut self, stmt: MirStmt) {
        if let Some(first) = self.blocks.first_mut() {
            first.stmts.insert(0, stmt);
        } else {
            self.cur_stmts.insert(0, stmt);
        }
    }

    fn lower_while(&mut self, cond: &Expr, body: &Block) -> Result<(), LowerError> {
        let hdr_bb = self.fresh_bb("while_hdr");
        let body_bb = self.fresh_bb("while_body");
        let exit_bb = self.fresh_bb("while_exit");

        self.terminate(MirTerminator::Jump(hdr_bb.clone()));
        self.start_block(hdr_bb.clone());
        self.regions.loop_start();
        let cval = self.lower_expr(cond, Some(&ResolvedTy::Int(IntKind::Bool)))?;
        let LoweredVal::Scalar { op: cop, .. } = cval else {
            return Err(err("`while` condition must be scalar/bool"));
        };
        self.terminate(MirTerminator::BranchCmp {
            lhs: cop,
            cmp: MirCmp::Ne,
            rhs: MirOperand::ConstI64(0),
            then_bb: body_bb.clone(),
            else_bb: exit_bb.clone(),
        });

        self.loop_stack
            .push((hdr_bb.clone(), exit_bb.clone(), self.regions.scopes.len()));
        self.start_block(body_bb);
        self.emit_coop_checkpoint();
        let _ = self.lower_block(body, None)?;
        if !self.terminated {
            self.terminate(MirTerminator::Jump(hdr_bb));
        }
        self.regions.loop_end();
        self.loop_stack.pop();

        self.start_block(exit_bb);
        Ok(())
    }

    fn lower_for(&mut self, var: &str, iter: &Expr, body: &Block) -> Result<(), LowerError> {
        let ExprKind::Binary {
            op: BinOp::Range,
            lhs,
            rhs,
        } = &iter.kind
        else {
            return Err(err("`for` loop currently requires range `start..end`"));
        };
        let sv = self.lower_expr(lhs, Some(&ResolvedTy::Int(IntKind::I64)))?;
        let ev = self.lower_expr(rhs, Some(&ResolvedTy::Int(IntKind::I64)))?;
        let (LoweredVal::Scalar { op: start_op, .. }, LoweredVal::Scalar { op: end_op, .. }) =
            (sv, ev)
        else {
            return Err(err("`for` range bounds must be integers"));
        };

        let ivar = self.fresh_local(&format!("for_{var}"), MirType::I64);
        let end_loc = self.fresh_local("for_end", MirType::I64);
        self.emit(MirStmt::Assign {
            dst: ivar.clone(),
            val: start_op,
        });
        self.emit(MirStmt::Assign {
            dst: end_loc.clone(),
            val: end_op,
        });

        let hdr_bb = self.fresh_bb("for_hdr");
        let body_bb = self.fresh_bb("for_body");
        let step_bb = self.fresh_bb("for_step");
        let exit_bb = self.fresh_bb("for_exit");

        self.terminate(MirTerminator::Jump(hdr_bb.clone()));
        self.start_block(hdr_bb.clone());
        self.terminate(MirTerminator::BranchCmp {
            lhs: MirOperand::Local(ivar.clone()),
            cmp: MirCmp::Lt,
            rhs: MirOperand::Local(end_loc),
            then_bb: body_bb.clone(),
            else_bb: exit_bb.clone(),
        });

        let saved_vars = self.vars.clone();
        self.vars.insert(
            var.to_string(),
            VarBinding {
                mir_name: ivar.clone(),
                ty: ResolvedTy::Int(IntKind::I64),
                is_ptr_to_scalar: false,
            },
        );
        self.loop_stack
            .push((step_bb.clone(), exit_bb.clone(), self.regions.scopes.len()));
        self.regions.loop_start();
        self.start_block(body_bb);
        self.emit_coop_checkpoint();
        let _ = self.lower_block(body, None)?;
        if !self.terminated {
            self.terminate(MirTerminator::Jump(step_bb.clone()));
        }
        self.regions.loop_end();
        self.loop_stack.pop();
        self.vars = saved_vars;

        self.start_block(step_bb);
        self.emit(MirStmt::BinOp {
            dst: ivar.clone(),
            op: MirBinOp::Add,
            lhs: MirOperand::Local(ivar),
            rhs: MirOperand::ConstI64(1),
            nsw: false,
        });
        self.terminate(MirTerminator::Jump(hdr_bb));

        self.start_block(exit_bb);
        Ok(())
    }

    fn lower_match(
        &mut self,
        scrutinee: &Expr,
        arms: &[MatchArm],
        expected: Option<&ResolvedTy>,
    ) -> Result<LoweredVal, LowerError> {
        let sval = self.lower_expr(scrutinee, None)?;
        if let Some(missing) = self.index.uncovered(arms, &sval.ty())? {
            let message = format!("`match` doesn't cover `{missing}`");
            return Err(err(message).code(LowerError::MATCH));
        }
        let join_bb = self.fresh_bb("match_join");
        let mut res_ty: Option<ResolvedTy> = expected.cloned();
        let mut agg_res_ptr: Option<String> = None;
        let mut scalar_res_loc: Option<String> = None;

        // Pre-allocate result slot if expected type is known
        if let Some(ref ety) = res_ty {
            if ety.is_aggregate() {
                let words = self.index.word_count(ety)?;
                let ptr = self.fresh_local("match_agg", MirType::PtrI64);
                self.inject_entry_stmt(MirStmt::StackAllocWords {
                    dst: ptr.clone(),
                    words: words.max(1),
                });
                agg_res_ptr = Some(ptr);
            } else if *ety != ResolvedTy::Unit {
                scalar_res_loc = Some(self.fresh_local("match_res", ety.scalar_mir_type()));
            }
        }

        // Load scrutinee tag once if enum
        let scrut_tag = match &sval {
            LoweredVal::AggregatePtr {
                ptr_local,
                ty: ResolvedTy::Enum { .. },
            } => {
                let tag = self.fresh_local("tag", MirType::I64);
                self.emit(MirStmt::LoadI64 {
                    dst: tag.clone(),
                    base: ptr_local.clone(),
                    idx: MirOperand::ConstI64(0),
                    bounds_proven: true,
                });
                Some(MirOperand::Local(tag))
            }
            LoweredVal::Scalar { op, .. } => Some(op.clone()),
            _ => None,
        };

        let mut next_test_bb = self.fresh_bb("match_arm_0");
        self.terminate(MirTerminator::Jump(next_test_bb.clone()));

        let mut any_reaches_join = false;

        for (arm_idx, arm) in arms.iter().enumerate() {
            self.start_block(next_test_bb);
            let body_bb = self.fresh_bb(&format!("match_body_{arm_idx}"));
            let fail_bb = self.fresh_bb(&format!("match_next_{}", arm_idx + 1));
            next_test_bb = fail_bb.clone();

            let saved_vars = self.vars.clone();
            match &arm.pattern {
                Pattern::Wildcard(_) => {
                    self.terminate(MirTerminator::Jump(body_bb.clone()));
                }
                Pattern::Ident(name, _) | Pattern::MutIdent(name, _) => {
                    self.bind_pattern(&arm.pattern, sval.clone(), None)?;
                    let _ = name;
                    self.terminate(MirTerminator::Jump(body_bb.clone()));
                }
                Pattern::IntLit(raw, _) => {
                    if sval.ty().is_int128() {
                        let lit = self.lower_i128_literal(raw, sval.ty())?;
                        let eq = self.lower_i128_cmp(MirCmp::Eq, &sval, &lit)?;
                        let LoweredVal::Scalar { op: eq_op, .. } = eq else {
                            unreachable!()
                        };
                        self.terminate(MirTerminator::BranchCmp {
                            lhs: eq_op,
                            cmp: MirCmp::Ne,
                            rhs: MirOperand::ConstI64(0),
                            then_bb: body_bb.clone(),
                            else_bb: fail_bb.clone(),
                        });
                    } else {
                        let n = raw
                            .replace('_', "")
                            .parse::<i64>()
                            .map_err(|_| err(format!("invalid int pattern `{raw}`")))?;
                        let op = scrut_tag
                            .clone()
                            .ok_or_else(|| err("int pattern requires scalar scrutinee"))?;
                        self.terminate(MirTerminator::BranchCmp {
                            lhs: op,
                            cmp: MirCmp::Eq,
                            rhs: MirOperand::ConstI64(n),
                            then_bb: body_bb.clone(),
                            else_bb: fail_bb.clone(),
                        });
                    }
                }
                Pattern::BoolLit(b, _) => {
                    let op = scrut_tag
                        .clone()
                        .ok_or_else(|| err("bool pattern requires scalar scrutinee"))?;
                    self.terminate(MirTerminator::BranchCmp {
                        lhs: op,
                        cmp: MirCmp::Eq,
                        rhs: MirOperand::ConstI64(if *b { 1 } else { 0 }),
                        then_bb: body_bb.clone(),
                        else_bb: fail_bb.clone(),
                    });
                }
                Pattern::Variant { path, args, .. } => {
                    let LoweredVal::AggregatePtr {
                        ptr_local,
                        ty: ResolvedTy::Enum { name, type_args },
                    } = &sval
                    else {
                        return Err(err("variant pattern requires enum scrutinee"));
                    };
                    let vname = path.last_ident();
                    let variants = self.index.enum_variants(name, type_args)?;
                    let (tag_val, _, field_tys) = variants
                        .into_iter()
                        .find(|(_, vn, _)| vn == vname)
                        .ok_or_else(|| err(format!("enum `{name}` has no variant `{vname}`")))?;

                    let op = scrut_tag.clone().unwrap();
                    self.terminate(MirTerminator::BranchCmp {
                        lhs: op,
                        cmp: MirCmp::Eq,
                        rhs: MirOperand::ConstI64(tag_val),
                        then_bb: body_bb.clone(),
                        else_bb: fail_bb.clone(),
                    });

                    self.start_block(body_bb.clone());
                    self.match_payload(args, ptr_local, &field_tys, &fail_bb)?;
                    let arm_val = self.lower_expr(&arm.body, res_ty.as_ref())?;
                    self.store_match_arm_result(
                        arm_val,
                        &mut res_ty,
                        &mut agg_res_ptr,
                        &mut scalar_res_loc,
                        &join_bb,
                        &mut any_reaches_join,
                    )?;
                    self.vars = saved_vars;
                    continue;
                }
                Pattern::Tuple(..) => {
                    return Err(err("tuple pattern in match not yet supported"));
                }
            }

            self.start_block(body_bb);
            let arm_val = self.lower_expr(&arm.body, res_ty.as_ref())?;
            self.store_match_arm_result(
                arm_val,
                &mut res_ty,
                &mut agg_res_ptr,
                &mut scalar_res_loc,
                &join_bb,
                &mut any_reaches_join,
            )?;
            self.vars = saved_vars;
        }

        // No arm matched. There is no result to read, so this must not reach the join block.
        self.start_block(next_test_bb);
        if !any_reaches_join
            || !matches!(
                arms.last().map(|arm| &arm.pattern),
                Some(Pattern::Wildcard(_) | Pattern::Ident(..) | Pattern::MutIdent(..))
            )
        {
            self.emit(MirStmt::Trap { code: 108 });
        }
        if any_reaches_join {
            self.terminate(MirTerminator::Jump(join_bb.clone()));
            self.start_block(join_bb);
        } else if let (Some(dst), Some(ty)) = (&scalar_res_loc, &res_ty) {
            // Every arm leaves, so this value is never read.
            let val = match ty.scalar_mir_type() {
                MirType::F32 => MirOperand::ConstF32(0),
                MirType::F64 => MirOperand::ConstF64(0),
                _ => MirOperand::ConstI64(0),
            };
            self.emit(MirStmt::Assign {
                dst: dst.clone(),
                val,
            });
        }

        if let Some(ptr) = agg_res_ptr {
            Ok(LoweredVal::AggregatePtr {
                ptr_local: ptr,
                ty: res_ty.unwrap_or(ResolvedTy::Unit),
            })
        } else if let Some(loc) = scalar_res_loc {
            Ok(LoweredVal::Scalar {
                op: MirOperand::Local(loc),
                ty: res_ty.unwrap_or(ResolvedTy::Int(IntKind::I64)),
            })
        } else {
            Ok(LoweredVal::Unit)
        }
    }

    /// Tests and binds the payload of a variant whose tag already matched, at any depth, as in
    /// `Err(Kind(LineTooLong))`. A mismatch jumps to `fail_bb`; otherwise lowering continues in
    /// a block where every name is bound.
    fn match_payload(
        &mut self,
        patterns: &[Pattern],
        payload: &str,
        types: &[ResolvedTy],
        fail_bb: &str,
    ) -> Result<(), LowerError> {
        let mut off = 1u64;
        for (pattern, ty) in patterns.iter().zip(types) {
            let value = self.load_val_from_words(payload, off, ty)?;
            off += self.index.word_count(ty)?;
            let matched = match pattern {
                Pattern::Wildcard(_) => continue,
                Pattern::Ident(..) | Pattern::MutIdent(..) | Pattern::Tuple(..) => {
                    self.bind_pattern(pattern, value, Some(ty))?;
                    continue;
                }
                Pattern::Variant { path, args, .. } => {
                    let LoweredVal::AggregatePtr {
                        ptr_local,
                        ty: ResolvedTy::Enum { name, type_args },
                    } = value
                    else {
                        return Err(err("nested variant pattern on non-enum"));
                    };
                    let variant = path.last_ident();
                    let (tag, _, fields) = self
                        .index
                        .enum_variants(&name, &type_args)?
                        .into_iter()
                        .find(|(_, v, _)| v == variant)
                        .ok_or_else(|| err(format!("enum `{name}` has no variant `{variant}`")))?;
                    let actual = self.word(&ptr_local, 0);
                    let same = self.compare(actual, MirCmp::Eq, MirOperand::ConstI64(tag));
                    let inner = self.fresh_bb("nested_ok");
                    self.branch(same, &inner, fail_bb);
                    self.start_block(inner);
                    self.match_payload(args, &ptr_local, &fields, fail_bb)?;
                    continue;
                }
                Pattern::IntLit(raw, _) if value.ty().is_int128() => {
                    let literal = self.lower_i128_literal(raw, value.ty())?;
                    let LoweredVal::Scalar { op, .. } =
                        self.lower_i128_cmp(MirCmp::Eq, &value, &literal)?
                    else {
                        unreachable!()
                    };
                    op
                }
                Pattern::IntLit(..) | Pattern::BoolLit(..) => {
                    let LoweredVal::Scalar { op, .. } = value else {
                        return Err(err("literal pattern requires a scalar payload"));
                    };
                    let expected = match pattern {
                        Pattern::IntLit(raw, _) => raw
                            .replace('_', "")
                            .parse::<i64>()
                            .map_err(|_| err(format!("invalid int pattern `{raw}`")))?,
                        Pattern::BoolLit(b, _) => i64::from(*b),
                        _ => unreachable!(),
                    };
                    self.compare(op, MirCmp::Eq, MirOperand::ConstI64(expected))
                }
            };
            let next = self.fresh_bb("lit_ok");
            self.branch(matched, &next, fail_bb);
            self.start_block(next);
        }
        Ok(())
    }

    fn store_match_arm_result(
        &mut self,
        arm_val: LoweredVal,
        res_ty: &mut Option<ResolvedTy>,
        agg_res_ptr: &mut Option<String>,
        scalar_res_loc: &mut Option<String>,
        join_bb: &str,
        any_reaches_join: &mut bool,
    ) -> Result<(), LowerError> {
        if self.terminated {
            return Ok(());
        }
        *any_reaches_join = true;
        let arm_val = if let LoweredVal::StrConst(ref text) = arm_val {
            self.materialize_str_const(text)?
        } else {
            arm_val
        };
        if res_ty.is_none() && arm_val.ty() != ResolvedTy::Unit {
            let ty = arm_val.ty();
            if ty.is_aggregate() {
                let words = self.index.word_count(&ty)?;
                let ptr = self.fresh_local("match_agg", MirType::PtrI64);
                self.inject_entry_stmt(MirStmt::StackAllocWords {
                    dst: ptr.clone(),
                    words: words.max(1),
                });
                *agg_res_ptr = Some(ptr);
            } else {
                *scalar_res_loc = Some(self.fresh_local("match_res", ty.scalar_mir_type()));
            }
            *res_ty = Some(ty);
        }
        if let Some(ty) = res_ty.as_ref() {
            Self::validate_type(ty, &arm_val.ty())?;
        }
        if let Some(ptr) = agg_res_ptr {
            self.store_val_into_words(&arm_val, ptr, 0)?;
        } else if let Some(loc) = scalar_res_loc
            && let LoweredVal::Scalar { op, .. } = arm_val
        {
            self.emit(MirStmt::Assign {
                dst: loc.clone(),
                val: op,
            });
        }
        self.terminate(MirTerminator::Jump(join_bb.to_string()));
        Ok(())
    }

    fn lower_try(&mut self, inner: &Expr) -> Result<LoweredVal, LowerError> {
        let val = self.lower_expr(inner, None)?;
        let LoweredVal::AggregatePtr {
            ptr_local,
            ty: ResolvedTy::Enum { name, type_args },
        } = val
        else {
            return Err(err("`?` operator requires `Result` or `Option` value"));
        };
        if name != "Result" && name != "Option" {
            return Err(err(format!(
                "`?` operator requires `Result` or `Option`, found `{name}`"
            )));
        }
        let out_ptr = self
            .ret_out_ptr
            .clone()
            .ok_or_else(|| err("`?` operator used in function not returning Result/Option"))?;

        let tag = self.fresh_local("try_tag", MirType::I64);
        self.emit(MirStmt::LoadI64 {
            dst: tag.clone(),
            base: ptr_local.clone(),
            idx: MirOperand::ConstI64(0),
            bounds_proven: true,
        });

        let err_bb = self.fresh_bb("try_err");
        let ok_bb = self.fresh_bb("try_ok");
        self.terminate(MirTerminator::BranchCmp {
            lhs: MirOperand::Local(tag),
            cmp: MirCmp::Eq,
            rhs: MirOperand::ConstI64(0),
            then_bb: err_bb.clone(),
            else_bb: ok_bb.clone(),
        });

        // Early return Err/None
        self.start_block(err_bb);
        self.emit(MirStmt::StoreI64 {
            base: out_ptr.clone(),
            idx: MirOperand::ConstI64(0),
            val: MirOperand::ConstI64(0),
            bounds_proven: true,
        });
        if name == "Result"
            && let Some(err_ty) = type_args.get(1)
        {
            let err_words = self.index.word_count(err_ty)?;
            if self.index.contains_view(err_ty) {
                let src = self.regions.failure(&ptr_local);
                self.regions
                    .check_depth(src, self.regions.slot(&out_ptr), "`?` returns it");
                self.regions.mark(&out_ptr, src);
            }
            for w in 0..err_words {
                let tmp = self.fresh_local("err_cp", MirType::I64);
                self.emit(MirStmt::LoadI64 {
                    dst: tmp.clone(),
                    base: ptr_local.clone(),
                    idx: MirOperand::ConstI64((1 + w) as i64),
                    bounds_proven: true,
                });
                self.emit(MirStmt::StoreI64 {
                    base: out_ptr.clone(),
                    idx: MirOperand::ConstI64((1 + w) as i64),
                    val: MirOperand::Local(tmp),
                    bounds_proven: true,
                });
            }
        }
        self.terminate(MirTerminator::Return);

        // Unwrap Ok/Some payload
        self.start_block(ok_bb);
        let ok_ty = type_args.first().cloned().unwrap_or(ResolvedTy::Unit);
        self.load_val_from_words(&ptr_local, 1, &ok_ty)
    }

    fn construct_variant(
        &mut self,
        enum_name: &str,
        variant_name: &str,
        args: &[CallArg],
        expected: Option<&ResolvedTy>,
    ) -> Result<LoweredVal, LowerError> {
        let mut type_args = match expected {
            Some(ResolvedTy::Enum { name, type_args }) if name == enum_name => type_args.clone(),
            _ => Vec::new(),
        };

        // Infer Option/Result type args when `expected` wasn't provided
        if enum_name == "Option" && type_args.is_empty() {
            if variant_name == "Some"
                && let Some(a0) = args.first()
            {
                let v0 = self.lower_expr(&a0.expr, None)?;
                let ety = ResolvedTy::Enum {
                    name: "Option".into(),
                    type_args: vec![v0.ty()],
                };
                let ptr = self.alloc_aggregate("opt_some", &ety)?;
                self.emit(MirStmt::StoreI64 {
                    base: ptr.clone(),
                    idx: MirOperand::ConstI64(0),
                    val: MirOperand::ConstI64(1),
                    bounds_proven: true,
                });
                self.store_val_into_words(&v0, &ptr, 1)?;
                return Ok(LoweredVal::AggregatePtr {
                    ptr_local: ptr,
                    ty: ety,
                });
            }
            type_args = vec![ResolvedTy::Int(IntKind::I64)];
        }
        if enum_name == "Result" && type_args.is_empty() {
            if variant_name == "Ok"
                && let Some(a0) = args.first()
            {
                let v0 = self.lower_expr(&a0.expr, None)?;
                let err_fallback = match &self.ret_ty {
                    ResolvedTy::Enum { name, type_args } if name == "Result" => type_args
                        .get(1)
                        .cloned()
                        .unwrap_or(ResolvedTy::Int(IntKind::I64)),
                    _ => ResolvedTy::Int(IntKind::I64),
                };
                let ety = ResolvedTy::Enum {
                    name: "Result".into(),
                    type_args: vec![v0.ty(), err_fallback],
                };
                let ptr = self.alloc_aggregate("res_ok", &ety)?;
                self.emit(MirStmt::StoreI64 {
                    base: ptr.clone(),
                    idx: MirOperand::ConstI64(0),
                    val: MirOperand::ConstI64(1),
                    bounds_proven: true,
                });
                self.store_val_into_words(&v0, &ptr, 1)?;
                return Ok(LoweredVal::AggregatePtr {
                    ptr_local: ptr,
                    ty: ety,
                });
            }
            if variant_name == "Err"
                && let Some(a0) = args.first()
            {
                let v0 = self.lower_expr(&a0.expr, None)?;
                let ok_fallback = match &self.ret_ty {
                    ResolvedTy::Enum { name, type_args } if name == "Result" => type_args
                        .first()
                        .cloned()
                        .unwrap_or(ResolvedTy::Int(IntKind::I64)),
                    _ => ResolvedTy::Int(IntKind::I64),
                };
                let ety = ResolvedTy::Enum {
                    name: "Result".into(),
                    type_args: vec![ok_fallback, v0.ty()],
                };
                let ptr = self.alloc_aggregate("res_err", &ety)?;
                self.emit(MirStmt::StoreI64 {
                    base: ptr.clone(),
                    idx: MirOperand::ConstI64(0),
                    val: MirOperand::ConstI64(0),
                    bounds_proven: true,
                });
                self.store_val_into_words(&v0, &ptr, 1)?;
                return Ok(LoweredVal::AggregatePtr {
                    ptr_local: ptr,
                    ty: ety,
                });
            }
            type_args = vec![ResolvedTy::Int(IntKind::I64), ResolvedTy::Int(IntKind::I64)];
        }

        let mut values = Vec::new();
        if type_args.is_empty()
            && let Some(decl) = self
                .index
                .enums
                .get(enum_name)
                .filter(|d| !d.generics.is_empty())
                .cloned()
        {
            let variant = decl
                .variants
                .iter()
                .find(|v| v.name == variant_name)
                .ok_or_else(|| err(format!("unknown variant `{enum_name}::{variant_name}`")))?;
            if variant.fields.len() != args.len() {
                return Err(err(format!(
                    "wrong payload arity for `{enum_name}::{variant_name}`"
                )));
            }
            let mut bindings = BTreeMap::new();
            for (formal, arg) in variant.fields.iter().zip(args) {
                let hint = self.index.resolve_type(formal, &bindings).ok();
                let mut value = self.lower_with_variant_head(&arg.expr, hint.as_ref(), formal)?;
                if let LoweredVal::StrConst(text) = &value {
                    value = self.materialize_str_const(text)?;
                }
                infer_type_arguments(
                    formal,
                    &value.ty(),
                    &decl.generics,
                    &mut bindings,
                    ResolvedTy::type_arguments,
                )
                .map_err(err)?;
                values.push(self.snapshot(value)?);
            }
            for generic in decl.generics.iter().filter(|g| !g.is_effect) {
                let ty = bindings
                    .remove(&generic.name)
                    .or_else(|| {
                        // A payload such as Ok(T) leaves the opposite arm's type unconstrained.
                        variant
                            .shadows_builtin
                            .then_some(ResolvedTy::Int(IntKind::I64))
                    })
                    .ok_or_else(|| err(cannot_infer(&generic.name)))?;
                type_args.push(ty);
            }
        }
        let variants = self.index.enum_variants(enum_name, &type_args)?;
        let (tag, _, field_tys) = variants
            .into_iter()
            .find(|(_, vn, _)| vn == variant_name)
            .ok_or_else(|| err(format!("unknown variant `{enum_name}::{variant_name}`")))?;

        let ety = ResolvedTy::Enum {
            name: enum_name.to_string(),
            type_args,
        };
        let ptr = self.alloc_aggregate(&format!("en_{variant_name}"), &ety)?;
        self.emit(MirStmt::StoreI64 {
            base: ptr.clone(),
            idx: MirOperand::ConstI64(0),
            val: MirOperand::ConstI64(tag),
            bounds_proven: true,
        });
        let mut off = 1u64;
        let mut values = values.into_iter();
        for (a, fty) in args.iter().zip(field_tys.iter()) {
            let av = match values.next() {
                Some(value) => value,
                None => self.lower_expr(&a.expr, Some(fty))?,
            };
            if enum_name == "Result" {
                // A nested `Result` keeps its own `Err`, so only a plain payload is exempt.
                let plain = variant_name == "Ok" && !self.index.holds_result(fty);
                self.regions.wrap = Some(if plain {
                    regions::Wrap::Ok
                } else {
                    regions::Wrap::Err
                });
            }
            self.store_val_into_words(&av, &ptr, off)?;
            self.regions.wrap = None;
            off += self.index.word_count(fty)?;
        }
        Ok(LoweredVal::AggregatePtr {
            ptr_local: ptr,
            ty: ety,
        })
    }

    fn lower_call(
        &mut self,
        callee: &Expr,
        args: &[CallArg],
        expected: Option<&ResolvedTy>,
    ) -> Result<LoweredVal, LowerError> {
        let call_site = (self.regions.at.start, self.regions.at.end);
        // 0. Zero-allocation inline closure invocation (`let f = |x| ...; f(a)`)
        if let ExprKind::Ident(fname) = &callee.kind
            && let Some(closure) = self.closures.get(fname).cloned()
        {
            if closure.params.len() != args.len() {
                return Err(err(format!(
                    "closure `{fname}` expected {} args, got {}",
                    closure.params.len(),
                    args.len()
                )));
            }
            let mut arg_vals = Vec::with_capacity(args.len());
            for (i, (a, mode)) in args.iter().zip(&closure.modes).enumerate() {
                closures::check_mode(fname, i, *mode, a.mode)?;
                let ty = closure.declared.as_ref().map(|(params, _)| &params[i]);
                arg_vals.push(if *mode == ParamMode::Mut {
                    closures::Passed::Place(self.mut_argument(a, &closure, ty)?)
                } else {
                    let value = self.lower_expr(&a.expr, ty)?;
                    closures::Passed::Value(match ty {
                        Some(ty) => self.convert(value, ty)?,
                        None => value,
                    })
                });
            }
            let saved_vars = std::mem::replace(&mut self.vars, closure.captures);
            let saved_closures = std::mem::replace(&mut self.closures, closure.captured_closures);
            for (pname, passed) in closure.params.iter().zip(arg_vals) {
                match passed {
                    closures::Passed::Value(v) => {
                        self.bind_pattern(&Pattern::Ident(pname.clone(), callee.span), v, None)?;
                    }
                    closures::Passed::Place(binding) => {
                        self.vars.insert(pname.clone(), binding);
                    }
                }
            }
            let saved_std = std::mem::replace(&mut self.std_code, closure.std_code);
            let ret = closure.declared.map(|(_, ret)| ret);
            let res = self.closure_body(&closure.body, ret, expected);
            self.std_code = saved_std;
            self.vars = saved_vars;
            self.closures = saved_closures;
            self.regions.resolved.insert(call_site);
            return res;
        }

        if let ExprKind::Path(p) = &callee.kind
            && let Some(v) = self.core_primitive(&p.display_str(), args)?
        {
            return Ok(v);
        }
        if let Some(pool) = self.pool_constructor(callee, args, expected)? {
            return Ok(pool);
        }
        if let Some(group_val) = self.try_lower_task_group_call(callee, args)? {
            return Ok(group_val);
        }

        // 0b. Built-in `layout_of[T](n)`
        if let ExprKind::Bracket { target, .. } = &callee.kind
            && matches!(&target.kind, ExprKind::Ident(n) if n == "layout_of")
        {
            let len_arg = args
                .first()
                .ok_or_else(|| err("`layout_of` requires length argument"))?;
            let lv = self.lower_expr(&len_arg.expr, Some(&ResolvedTy::Int(IntKind::I64)))?;
            let LoweredVal::Scalar { op: len_op, .. } = lv else {
                return Err(err("`layout_of` length must be an integer"));
            };
            if let ExprKind::Bracket { items, .. } = &callee.kind
                && self.type_arguments(items)?.as_slice() == [ResolvedTy::Int(IntKind::U8)]
            {
                let bytes = self.math(
                    MirBinOp::Add,
                    len_op,
                    MirOperand::ConstI64(trout_check::layout::POOL_SLICE_OVERHEAD as i64),
                );
                return Ok(LoweredVal::Scalar {
                    op: bytes,
                    ty: ResolvedTy::Int(IntKind::I64),
                });
            }
            let dst = self.fresh_local("layout_bytes", MirType::I64);
            self.emit(MirStmt::LayoutOfI64 {
                dst: dst.clone(),
                len: len_op,
            });
            return Ok(LoweredVal::Scalar {
                op: MirOperand::Local(dst),
                ty: ResolvedTy::Int(IntKind::I64),
            });
        }

        // 0c. Method calls on pools (`p.remaining()`, `p.alloc_slice[T]`, `p.try_alloc_slice[T]`,
        //     `p.alloc_box[dyn Spec]`, `p.try_alloc_box[dyn Spec]`),
        //     fixed pools (`ArenaPool`, `SlicePool`, `SlotPool`), `Str`/`Bytes`,
        //     scoped `dyn Spec` / `Box[dyn Spec] @p`, slices (`xs.freeze()`), and `impl` structs
        if let Some((recv_expr, method_name, method_type_args)) =
            self.extract_method_target(callee)?
        {
            // `@stack` pool methods
            if let ExprKind::Ident(pvar) = &recv_expr.kind
                && let Some(pb) = self.vars.get(pvar).cloned()
                && matches!(pb.ty, ResolvedTy::StackPool | ResolvedTy::Chunk)
            {
                let header = self.pool_header(&pb);
                match method_name.as_str() {
                    "try_split" => return self.split_stack(&header, args),
                    "remaining" => {
                        let dst = self.fresh_local("p_rem", MirType::I64);
                        self.emit(MirStmt::PoolRemaining {
                            dst: dst.clone(),
                            pool: header,
                        });
                        return Ok(LoweredVal::Scalar {
                            op: MirOperand::Local(dst),
                            ty: ResolvedTy::Int(IntKind::I64),
                        });
                    }
                    "alloc_slice" | "try_alloc_slice" => {
                        return self.lower_pool_alloc_slice(
                            &header,
                            method_name == "try_alloc_slice",
                            &method_type_args,
                            args,
                        );
                    }
                    "alloc_box" | "try_alloc_box" => {
                        return self.lower_pool_alloc_box(
                            &header,
                            method_name == "try_alloc_box",
                            &method_type_args,
                            args,
                            expected,
                        );
                    }
                    _ => {}
                }
            }

            // Slice / Bytes `.freeze()` (zero-cost MVS freeze)
            if method_name == "freeze" && args.is_empty() {
                return self.lower_expr(recv_expr, expected);
            }

            // A box read from a slice, `table[i].run(n)` or `table[i].cmd.run(n)`.
            if let Some(ResolvedTy::DynSpec(spec_name)) = self.peek_element_ty(recv_expr) {
                return self.lower_dyn_method_call(recv_expr, &spec_name, &method_name, args);
            }

            // Fixed pool (`ArenaPool` / `SlicePool` / `SlotPool`), `Bytes`/`Str`, and `dyn Spec` methods
            if let Some(rty) = self.peek_expr_resolved_ty(recv_expr) {
                match rty {
                    ResolvedTy::Pool { kind, elem, typed } => {
                        let (base, offset, _) = self.resolve_field_lvalue(recv_expr)?;
                        let header =
                            self.ptr_offset(&base, MirOperand::ConstI64((offset * 8) as i64));
                        self.regions.alias(&header, &base);
                        return self.pool_method(&header, kind, &elem, typed, &method_name, args);
                    }
                    ResolvedTy::Str | ResolvedTy::Bytes
                        if (method_name == "len" && args.is_empty())
                            || (method_name == "eq" && args.len() == 1) =>
                    {
                        let rv = self.lower_expr(recv_expr, None)?;
                        if method_name == "len" && args.is_empty() {
                            if let LoweredVal::AggregatePtr { ptr_local, .. } = rv {
                                let dst = self.fresh_local("b_len", MirType::I64);
                                self.emit(MirStmt::LoadI64 {
                                    dst: dst.clone(),
                                    base: ptr_local,
                                    idx: MirOperand::ConstI64(1),
                                    bounds_proven: true,
                                });
                                return Ok(LoweredVal::Scalar {
                                    op: MirOperand::Local(dst),
                                    ty: ResolvedTy::Int(IntKind::I64),
                                });
                            }
                        } else if method_name == "eq" && args.len() == 1 {
                            let ov = self.lower_expr(&args[0].expr, None)?;
                            return self.lower_bytes_eq(rv, ov);
                        }
                    }
                    ResolvedTy::DynSpec(spec_name) => {
                        return self.lower_dyn_method_call(
                            recv_expr,
                            &spec_name,
                            &method_name,
                            args,
                        );
                    }
                    _ => {}
                }
            }

            // Keep the receiver's complete type and evaluate a temporary receiver once.
            let place_ty = self.peek_expr_resolved_ty(recv_expr);
            let mut temporary = None;
            let recv_ty = if let Some(ty) = place_ty {
                ty
            } else {
                let value = self.lower_expr(recv_expr, None)?;
                let ty = value.ty();
                temporary = Some(value);
                ty
            };
            if (matches!(recv_ty, ResolvedTy::Int(kind) if kind != IntKind::Bool)
                || recv_ty.is_int128())
                && matches!(
                    method_name.as_str(),
                    "leading_zeros"
                        | "trailing_zeros"
                        | "count_ones"
                        | "swap_bytes"
                        | "rotate_left"
                        | "rotate_right"
                )
            {
                let rv = match temporary {
                    Some(v) => v,
                    None => self.lower_expr(recv_expr, None)?,
                };
                let is_rotate = matches!(method_name.as_str(), "rotate_left" | "rotate_right");
                let shift = if is_rotate {
                    if args.len() != 1 {
                        return Err(err(format!(
                            "`{method_name}` expects 1 argument, got {}",
                            args.len()
                        )));
                    }
                    Some(self.int_expr(&args[0].expr)?)
                } else {
                    if !args.is_empty() {
                        return Err(err(format!(
                            "`{method_name}` expects 0 arguments, got {}",
                            args.len()
                        )));
                    }
                    None
                };
                if rv.ty().is_int128() {
                    return self.lower_i128_bit_intrinsic(&method_name, rv, shift);
                }
                return self.lower_bit_intrinsic(&method_name, rv, shift);
            }
            if let Some(rname) = recv_ty.type_name()
                && let Some(key) = self
                    .index
                    .methods
                    .get(&(rname.to_owned(), method_name))
                    .cloned()
            {
                let mutable = matches!(
                    self.index.fns[&key].decl.sig.params.first(),
                    Some(Param::Receiver {
                        mode: ParamMode::Mut,
                        ..
                    })
                );
                let mut scalar_writeback = None;
                let normalized_recv_ty = if recv_ty == ResolvedTy::StrLit {
                    ResolvedTy::Str
                } else {
                    recv_ty
                };
                let ptr = if mutable && temporary.is_none() && normalized_recv_ty.is_aggregate() {
                    let (base, offset, _) = self.resolve_field_lvalue(recv_expr)?;
                    let ptr = self.ptr_offset(&base, MirOperand::ConstI64((offset * 8) as i64));
                    self.regions.alias(&ptr, &base);
                    ptr
                } else if mutable && temporary.is_none() {
                    if let ExprKind::Ident(vname) = &recv_expr.kind
                        && let Some(b) = self.vars.get(vname).cloned()
                    {
                        if b.is_ptr_to_scalar {
                            b.mir_name
                        } else {
                            let slot = self.fresh_local("self_mut", MirType::PtrI64);
                            self.emit(MirStmt::StackAllocWords {
                                dst: slot.clone(),
                                words: 1,
                            });
                            let cur = self.read_var(&b);
                            self.store_val_into_words(&cur, &slot, 0)?;
                            scalar_writeback = Some((b, slot.clone()));
                            slot
                        }
                    } else {
                        return Err(err("mutable method receiver must be a variable"));
                    }
                } else {
                    let mut value = match temporary {
                        Some(value) => value,
                        None => self.lower_expr(recv_expr, None)?,
                    };
                    if let LoweredVal::StrConst(text) = &value {
                        value = self.materialize_str_const(text)?;
                    }
                    let ptr = self.alloc_aggregate("self_cp", &normalized_recv_ty)?;
                    self.store_val_into_words(&value, &ptr, 0)?;
                    ptr
                };
                let result = self.lower_template_call(
                    &key,
                    args,
                    &method_type_args,
                    &Self::call_effects(callee),
                    Some((ptr, normalized_recv_ty, regions::value_name(recv_expr))),
                    None,
                )?;
                if let Some((b, slot)) = scalar_writeback {
                    self.write_back(vec![(b, slot)])?;
                }
                return Ok(result);
            }
        }

        // 0d. Built-in test assertions (`assert`, `assert_eq`)
        if let ExprKind::Ident(fname) = &callee.kind {
            if fname == "assert" {
                let arg = args
                    .first()
                    .ok_or_else(|| err("`assert` expects 1 boolean argument"))?;
                let cv = self.lower_expr(&arg.expr, Some(&ResolvedTy::Int(IntKind::Bool)))?;
                let LoweredVal::Scalar { op: cond_op, .. } = cv else {
                    return Err(err("`assert` condition must be a boolean"));
                };
                self.emit_trap_if_zero(cond_op, 100);
                return Ok(LoweredVal::Unit);
            }
            if fname == "assert_eq" {
                if args.len() < 2 {
                    return Err(err("`assert_eq` expects 2 arguments"));
                }
                let l_hint = if Self::is_numeric_lit(&args[0].expr) {
                    self.argument_type(&args[1].expr)
                } else {
                    None
                };
                let lv = self.lower_expr(&args[0].expr, l_hint.as_ref())?;
                let lt = lv.ty();
                let hint =
                    (!matches!(lt, ResolvedTy::Str | ResolvedTy::Bytes | ResolvedTy::StrLit))
                        .then_some(&lt);
                let rv = self.lower_expr(&args[1].expr, hint)?;
                let eq_op = if matches!(
                    lv,
                    LoweredVal::StrConst(_)
                        | LoweredVal::AggregatePtr {
                            ty: ResolvedTy::Str | ResolvedTy::Bytes,
                            ..
                        }
                ) || matches!(
                    rv,
                    LoweredVal::StrConst(_)
                        | LoweredVal::AggregatePtr {
                            ty: ResolvedTy::Str | ResolvedTy::Bytes,
                            ..
                        }
                ) {
                    let LoweredVal::Scalar { op, .. } = self.lower_bytes_eq(lv, rv)? else {
                        unreachable!()
                    };
                    op
                } else if lv.ty().is_int128() {
                    let LoweredVal::Scalar { op, .. } =
                        self.lower_i128_cmp(MirCmp::Eq, &lv, &rv)?
                    else {
                        unreachable!()
                    };
                    op
                } else if let (
                    LoweredVal::AggregatePtr {
                        ptr_local: lp,
                        ty:
                            ResolvedTy::Enum {
                                name: ln,
                                type_args: lta,
                            },
                    },
                    LoweredVal::AggregatePtr {
                        ptr_local: rp,
                        ty:
                            ResolvedTy::Enum {
                                name: rn,
                                type_args: rta,
                            },
                    },
                ) = (&lv, &rv)
                    && ln == rn
                    && lta == rta
                    && self
                        .index
                        .enum_variants(ln, lta)
                        .is_ok_and(|vs| vs.iter().all(|(_, _, fs)| fs.is_empty()))
                {
                    let lt_loc = self.fresh_local("aetag_l", MirType::I64);
                    self.emit(MirStmt::LoadI64 {
                        dst: lt_loc.clone(),
                        base: lp.clone(),
                        idx: MirOperand::ConstI64(0),
                        bounds_proven: true,
                    });
                    let rt_loc = self.fresh_local("aetag_r", MirType::I64);
                    self.emit(MirStmt::LoadI64 {
                        dst: rt_loc.clone(),
                        base: rp.clone(),
                        idx: MirOperand::ConstI64(0),
                        bounds_proven: true,
                    });
                    let eq_loc = self.fresh_local("aeq", MirType::I64);
                    self.emit(MirStmt::Cmp {
                        dst: eq_loc.clone(),
                        lhs: MirOperand::Local(lt_loc),
                        cmp: MirCmp::Eq,
                        rhs: MirOperand::Local(rt_loc),
                    });
                    MirOperand::Local(eq_loc)
                } else if let (
                    LoweredVal::Scalar { op: lop, ty: lty },
                    LoweredVal::Scalar { op: rop, .. },
                ) = (lv, rv)
                {
                    let eq_loc = self.fresh_local("aeq", MirType::I64);
                    if lty.is_f64() {
                        self.emit(MirStmt::FCmp {
                            dst: eq_loc.clone(),
                            lhs: lop,
                            cmp: MirCmp::Eq,
                            rhs: rop,
                        });
                    } else if lty.is_f32() {
                        self.emit(MirStmt::F32Cmp {
                            dst: eq_loc.clone(),
                            lhs: lop,
                            cmp: MirCmp::Eq,
                            rhs: rop,
                        });
                    } else {
                        self.emit(MirStmt::Cmp {
                            dst: eq_loc.clone(),
                            lhs: lop,
                            cmp: MirCmp::Eq,
                            rhs: rop,
                        });
                    }
                    MirOperand::Local(eq_loc)
                } else {
                    return Err(err(
                        "`assert_eq` supports scalar values, unit enums, `Str`, and `Bytes`",
                    ));
                };
                self.emit_trap_if_zero(eq_op, 100);
                return Ok(LoweredVal::Unit);
            }
            if matches!(fname.as_str(), "str_eq" | "bytes_eq") {
                if args.len() < 2 {
                    return Err(err(format!("`{fname}` expects 2 arguments")));
                }
                let lv = self.lower_expr(&args[0].expr, None)?;
                let rv = self.lower_expr(&args[1].expr, None)?;
                return self.lower_bytes_eq(lv, rv);
            }
        }

        // Pool-backed storage and validated text-copy primitives.
        if let ExprKind::Path(p) = &callee.kind {
            let disp = p.display_str();
            match disp.as_str() {
                "Bytes::try_alloc" => return self.lower_bytes_try_alloc(args),
                "Bytes::from_str" => return self.copy_text(args, ResolvedTy::Bytes, false),
                "Bytes::into_str" => return self.freeze_text(args, false),
                "Bytes::into_str_prefix" => return self.freeze_text(args, true),
                "Str::from_lit" => return self.copy_text(args, ResolvedTy::Str, false),
                "Str::from_bytes" => return self.copy_text(args, ResolvedTy::Str, true),
                "Box::try_new_in" => {
                    if args.len() < 2 {
                        return Err(err("`Box::try_new_in(mut p, val)` requires 2 arguments"));
                    }
                    let ExprKind::Ident(pvar) = &args[0].expr.kind else {
                        return Err(err("`Box::try_new_in` first arg must be a `@stack` pool"));
                    };
                    let pb = self
                        .vars
                        .get(pvar)
                        .cloned()
                        .ok_or_else(|| err(format!("unknown pool `{pvar}`")))?;
                    return self.lower_pool_alloc_box(
                        &pb.mir_name,
                        true,
                        &[],
                        &args[1..],
                        expected,
                    );
                }
                _ => {}
            }
        }

        // 1. Built-in I/O printing helpers (`println`, `print_i64`, `print_f64`, `print_str`)
        if let ExprKind::Ident(fname) = &callee.kind
            && matches!(
                fname.as_str(),
                "println" | "print_i64" | "print_f64" | "print_str"
            )
        {
            let arg = args
                .first()
                .ok_or_else(|| err(format!("`{fname}` expects 1 argument")))?;
            let val = self.lower_expr(&arg.expr, None)?;
            match val {
                LoweredVal::StrConst(text) if text.contains('\0') => {
                    let len = MirOperand::ConstI64(text.len() as i64);
                    let dst = self.fresh_local("literal", MirType::PtrI64);
                    self.emit(MirStmt::ByteLiteral {
                        dst: dst.clone(),
                        text,
                    });
                    self.emit(MirStmt::PrintBytes {
                        ptr: MirOperand::Local(dst),
                        len,
                    });
                }
                LoweredVal::StrConst(text) => self.emit(MirStmt::PrintStr { text }),
                LoweredVal::AggregatePtr {
                    ptr_local,
                    ty: ResolvedTy::Str | ResolvedTy::Bytes,
                } => {
                    let data_ptr = self.fresh_local("pr_ptr", MirType::PtrI64);
                    let len_loc = self.fresh_local("pr_len", MirType::I64);
                    self.emit(MirStmt::LoadPtr {
                        dst: data_ptr.clone(),
                        base: ptr_local.clone(),
                        idx: MirOperand::ConstI64(0),
                    });
                    self.emit(MirStmt::LoadI64 {
                        dst: len_loc.clone(),
                        base: ptr_local,
                        idx: MirOperand::ConstI64(1),
                        bounds_proven: true,
                    });
                    self.emit(MirStmt::PrintBytes {
                        ptr: MirOperand::Local(data_ptr),
                        len: MirOperand::Local(len_loc),
                    });
                }
                val @ LoweredVal::AggregatePtr {
                    ty: ResolvedTy::I128 | ResolvedTy::U128,
                    ..
                } => self.lower_i128_println(val)?,
                LoweredVal::Scalar { op, ty } if ty.is_f64() => {
                    self.emit(MirStmt::PrintF64 { val: op })
                }
                LoweredVal::Scalar { op, ty } if ty.is_f32() => {
                    let wide = self.fresh_local("pr_f64", MirType::F64);
                    self.emit(MirStmt::F32ToF64 {
                        dst: wide.clone(),
                        val: op,
                    });
                    self.emit(MirStmt::PrintF64 {
                        val: MirOperand::Local(wide),
                    });
                }
                LoweredVal::Scalar { op, .. } => self.emit(MirStmt::PrintI64 { val: op }),
                _ => {
                    return Err(err(
                        "`println` supports string literals, `Str`, `Bytes`, ints, bools, and floats",
                    ));
                }
            }
            return Ok(LoweredVal::Unit);
        }

        // 2. Enum variant constructors (`Some`, `Ok`, `Err`, `Enum::Variant(...)`, bare `Variant(...)`)
        match &callee.kind {
            ExprKind::Ident(n) => {
                if let Some(ename) = self.index.variant_enum(n, expected, self.std_code)? {
                    let value = self.construct_variant(&ename, n, args, expected);
                    self.regions.resolved.insert(call_site);
                    return value;
                }
            }
            ExprKind::Path(p) if p.segments.len() == 2 => {
                let ename = &p.segments[p.segments.len() - 2].name;
                let vname = &p.segments[p.segments.len() - 1].name;
                if ename == "Option" || ename == "Result" || self.index.enums.contains_key(ename) {
                    let value = self.construct_variant(ename, vname, args, expected);
                    self.regions.resolved.insert(call_site);
                    return value;
                }
            }
            _ => {}
        }

        // 3. Direct or generic function call (`foo(a, b)` or `foo[f64, !Async](a, b)`)
        let (fn_name, explicit_targs) = match &callee.kind {
            ExprKind::Ident(n) => (self.index.callable_key(n)?, Vec::new()),
            ExprKind::Path(p) => (self.function_key(p)?, Vec::new()),
            ExprKind::Bracket { target, items } => {
                let name = match &target.kind {
                    ExprKind::Ident(n) => self.index.callable_key(n)?,
                    ExprKind::Path(p) => self.function_key(p)?,
                    _ => return Err(err("unsupported generic callee target")),
                };
                (name, self.type_arguments(items)?)
            }
            _ => return Err(err("unsupported indirect call expression")),
        };

        // 3a. Quarantined `trusted extern "C"` FFI calls -> always route through contract-guarded `trout_ffi_{name}`!
        if let Some(ext_sig) = self.index.extern_fns.get(&fn_name).cloned() {
            return self.lower_ffi_call(&ext_sig, args);
        }

        self.lower_template_call(
            &fn_name,
            args,
            &explicit_targs,
            &Self::call_effects(callee),
            None,
            self.type_parameter(callee).cloned().as_ref(),
        )
    }

    fn flow_arg(
        &mut self,
        local: &str,
        ty: &ResolvedTy,
        mutable: bool,
        name: Option<String>,
    ) -> regions::Arg {
        let place = if *ty == ResolvedTy::StackPool {
            regions::Place::Opaque
        } else if mutable {
            regions::Place::Slot
        } else {
            regions::Place::Copy
        };
        regions::Arg {
            local: self.index.contains_view(ty).then(|| self.regions.id(local)),
            place,
            name,
        }
    }

    fn call_effects(callee: &Expr) -> Vec<String> {
        match &callee.kind {
            ExprKind::Bracket { items, .. } => items
                .iter()
                .filter_map(|it| match it {
                    BracketItem::Effect(e) => Some(e.name.clone()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The type that the parameter `A` stands for in the callee `A::name`.
    fn type_parameter(&self, callee: &Expr) -> Option<&ResolvedTy> {
        match &callee.kind {
            ExprKind::Path(p) => match p.segments.as_slice() {
                [owner, _] => self.subst.get(&owner.name),
                _ => None,
            },
            ExprKind::Bracket { target, .. } => self.type_parameter(target),
            _ => None,
        }
    }

    fn function_key(&self, path: &Path) -> Result<String, LowerError> {
        if let [owner, member] = path.segments.as_slice()
            && let Some(ty) = self.subst.get(&owner.name)
        {
            let name = ty.type_name().unwrap_or_default();
            return self.index.callable_key(&format!("{name}::{}", member.name));
        }
        self.index.function_key(path)
    }

    fn lower_template_call(
        &mut self,
        fn_name: &str,
        args: &[CallArg],
        explicit: &[ResolvedTy],
        explicit_effects: &[String],
        receiver: Option<(String, ResolvedTy, Option<String>)>,
        // The type that a call such as `A::make(...)` goes through.
        owner: Option<&ResolvedTy>,
    ) -> Result<LoweredVal, LowerError> {
        let call_site = (self.regions.at.start, self.regions.at.end);
        let tmpl = self
            .index
            .fns
            .get(fn_name)
            .cloned()
            .ok_or_else(|| err(format!("unknown callee `{fn_name}`")))?;
        let sig = &tmpl.decl.sig;
        let params = &sig.params[usize::from(receiver.is_some())..];
        if params.len() != args.len() {
            return Err(err(format!(
                "`{fn_name}` expects {} arguments, got {}",
                params.len(),
                args.len()
            )));
        }
        let mut call_subst =
            explicit_bindings(fn_name, sig.declared_generics(), explicit).map_err(err)?;
        if let (Some(formal), Some(actual)) = (&tmpl.owner_type, owner) {
            infer_type_arguments(
                formal,
                actual,
                &sig.generics,
                &mut call_subst,
                ResolvedTy::type_arguments,
            )
            .map_err(err)?;
        }
        let mut mir_args = Vec::new();
        // One entry per MIR argument, describing what the callee could keep in it.
        let mut flow: Vec<regions::Arg> = Vec::new();
        if let (Some(formal), Some((ptr, actual, name))) = (&tmpl.receiver_type, receiver) {
            infer_type_arguments(
                formal,
                &actual,
                &sig.generics,
                &mut call_subst,
                ResolvedTy::type_arguments,
            )
            .map_err(err)?;
            if self.index.resolve_type(formal, &call_subst)? != actual {
                return Err(err(format!(
                    "receiver type does not match impl for `{fn_name}`"
                )));
            }
            let mutable = matches!(
                sig.params.first(),
                Some(Param::Receiver {
                    mode: ParamMode::Mut,
                    ..
                })
            );
            flow.push(self.flow_arg(&ptr, &actual, mutable, name));
            mir_args.push((MirOperand::Local(ptr), MirType::PtrI64));
        }

        // Typed expressions constrain unsuffixed literals without evaluating an argument early.
        for (param, arg) in params.iter().zip(args) {
            if let Param::Named {
                ty: ParamType::Type(formal),
                ..
            } = param
                && let Some(actual) = self.argument_type(&arg.expr)
            {
                infer_type_arguments(
                    formal,
                    &actual,
                    &sig.generics,
                    &mut call_subst,
                    ResolvedTy::type_arguments,
                )
                .map_err(err)?;
            }
        }
        if tmpl.channel_library
            && !self.channel_library
            && let Some(message) = call_subst.get("T")
        {
            self.check_channel_call(&tmpl.decl.sig.name, args, message)?;
        }
        let mut closure_bindings: BTreeMap<String, Closure> = BTreeMap::new();
        for (p, a) in params.iter().zip(args) {
            if let Param::Named {
                name,
                ty:
                    ParamType::Type(TypeExpr {
                        kind: TypeKind::Fn { .. },
                        ..
                    }),
                ..
            } = p
            {
                match &a.expr.kind {
                    ExprKind::Closure {
                        params,
                        modes,
                        body,
                    } => {
                        closure_bindings.insert(name.clone(), self.capture(params, modes, body));
                    }
                    ExprKind::Ident(cname) if self.closures.contains_key(cname) => {
                        closure_bindings.insert(name.clone(), self.closures[cname].clone());
                    }
                    ExprKind::Ident(fname)
                        if self.index.fns.contains_key(fname)
                            || self.index.names.resolve(fname) != Resolution::NotCallable =>
                    {
                        let key = self.index.callable_key(fname)?;
                        closure_bindings
                            .insert(name.clone(), self.closure_from_fn_ref(&key, &a.expr)?);
                    }
                    ExprKind::Path(p)
                        if self
                            .function_key(p)
                            .map_or(true, |k| self.index.fns.contains_key(&k)) =>
                    {
                        let key = self.function_key(p)?;
                        closure_bindings
                            .insert(name.clone(), self.closure_from_fn_ref(&key, &a.expr)?);
                    }
                    _ => {
                        return Err(err(format!(
                            "function parameter `{name}` expects an inline closure `|...| ...` or function reference"
                        )));
                    }
                }
            }
        }
        closures::check_modes(params, &closure_bindings)?;
        closures::check_closure_growth(&sig.name, &closure_bindings)?;

        let mut mut_scalar_writebacks: Vec<(VarBinding, String)> = Vec::new();
        for (p, a) in params.iter().zip(args) {
            let Param::Named { mode, ty, .. } = p else {
                return Err(err("method receiver not supported in free call"));
            };
            match ty {
                ParamType::StackPool => {
                    if let ExprKind::Ident(pvar) = &a.expr.kind
                        && let Some(pb) = self.vars.get(pvar).cloned()
                        && matches!(pb.ty, ResolvedTy::StackPool | ResolvedTy::Chunk)
                    {
                        let header = self.pool_header(&pb);
                        flow.push(self.flow_arg(
                            &header,
                            &ResolvedTy::StackPool,
                            true,
                            Some(pvar.clone()),
                        ));
                        mir_args.push((MirOperand::Local(header), MirType::PoolPtr));
                        continue;
                    }
                    return Err(err("`@stack` argument must be a stack pool variable"));
                }
                ParamType::Type(te) => {
                    if matches!(te.kind, TypeKind::Fn { .. }) {
                        continue; // monomorphized inline into callee
                    }
                    if *mode == ParamMode::Mut {
                        let pty = self.index.resolve_type(te, &call_subst)?;
                        flow.push(self.pass_mut(
                            a,
                            &pty,
                            &mut mir_args,
                            &mut mut_scalar_writebacks,
                        )?);
                    } else {
                        let expected = self.index.resolve_type(te, &call_subst).ok();
                        let mut av = self
                            .lower_with_variant_head(&a.expr, expected.as_ref(), te)
                            .map_err(|mut e| {
                                // `expected` can come from the other arguments.
                                let generic = self.index.resolve_type(te, &self.subst).is_err();
                                if generic && e.code == LowerError::TYPE {
                                    e.message = format!(
                                        "conflicting types for a type parameter of `{fn_name}`: {}",
                                        e.message
                                    );
                                }
                                e
                            })?;
                        if let LoweredVal::StrConst(s) = &av {
                            av = self.materialize_str_const(s)?;
                        }
                        infer_type_arguments(
                            te,
                            &av.ty(),
                            &sig.generics,
                            &mut call_subst,
                            ResolvedTy::type_arguments,
                        )
                        .map_err(err)?;
                        let pty = self.index.resolve_type(te, &call_subst)?;
                        Self::validate_type(&pty, &av.ty())?;
                        if let ResolvedTy::DynSpec(ref spec_name) = pty
                            && !matches!(av.ty(), ResolvedTy::DynSpec(_))
                        {
                            av = self.coerce_to_dyn(av, spec_name, false)?;
                        }
                        if pty.is_aggregate() {
                            // MVS value semantics: pass fresh stack copy for `in` aggregate!
                            let copy_ptr = self.alloc_aggregate("arg_cp", &pty)?;
                            self.store_val_into_words(&av, &copy_ptr, 0)?;
                            let name = regions::value_name(&a.expr);
                            flow.push(self.flow_arg(&copy_ptr, &pty, false, name));
                            mir_args.push((MirOperand::Local(copy_ptr), MirType::PtrI64));
                        } else if let LoweredVal::Scalar { op, .. } = self.snapshot(av)? {
                            flow.push(regions::Arg::scalar());
                            mir_args.push((op, pty.scalar_mir_type()));
                        } else {
                            return Err(err("expected scalar argument"));
                        }
                    }
                }
            }
        }

        self.infer_from_callbacks(params, &sig.generics, &closure_bindings, &mut call_subst)?;
        let type_args: Vec<ResolvedTy> = sig
            .generics
            .iter()
            .filter(|g| !g.is_effect)
            .map(|g| {
                let ty = call_subst
                    .get(&g.name)
                    .ok_or_else(|| err(cannot_infer(&g.name)))?;
                for bound in &g.bounds {
                    let ok = ty.type_name().is_some_and(|name| {
                        self.index
                            .spec_impls
                            .get(bound.owner_key().as_ref())
                            .is_some_and(|impls| impls.contains(name))
                    });
                    if !ok {
                        if *ty == ResolvedTy::Bytes && bound.last_ident().ends_with("Hash") {
                            return Err(err(format!(
                                "type `Bytes` cannot be used as hash keys: does not implement `{}`",
                                bound.display_str()
                            )));
                        }
                        return Err(err(format!(
                            "type `{}` does not implement `{}`",
                            ty.mangle(),
                            bound.display_str()
                        )));
                    }
                }
                Ok(ty.clone())
            })
            .collect::<Result<_, LowerError>>()?;
        let callee_ret_ty = match &tmpl.decl.sig.ret_type {
            Some(rt) => self.index.resolve_type(rt, &call_subst)?,
            None => ResolvedTy::Unit,
        };
        self.declare_types(params, &call_subst, &mut closure_bindings)?;

        if self.in_task() && self.call_may_suspend(&tmpl.decl, explicit_effects, &closure_bindings)
        {
            let result = self.inline_template(
                fn_name,
                tmpl,
                call_subst,
                mir_args,
                closure_bindings,
                callee_ret_ty,
            );
            self.regions.resolved.insert(call_site);
            let result = result?;
            self.write_back(mut_scalar_writebacks)?;
            return Ok(result);
        }
        self.pass_captures(
            &mut closure_bindings,
            args,
            &mut mir_args,
            &mut flow,
            &mut mut_scalar_writebacks,
        )?;
        let closure_tag = if closure_bindings.is_empty() {
            None
        } else {
            Some(self.index.closure_tag_for((
                fn_name.to_owned(),
                type_args.clone(),
                closure_bindings.clone(),
            ))?)
        };
        let callee_export =
            self.index
                .enqueue_mono(fn_name.to_owned(), type_args, closure_bindings, closure_tag);

        self.pass_mapping_owner(&callee_ret_ty, &mut mir_args);
        let callee_name = callee_export.clone();
        let result_val = if callee_ret_ty.is_aggregate() {
            let out_ptr = self.alloc_aggregate("call_ret", &callee_ret_ty)?;
            mir_args.push((MirOperand::Local(out_ptr.clone()), MirType::PtrI64));
            self.emit(MirStmt::Call {
                dst: None,
                callee: callee_export.into(),
                args: mir_args,
            });
            LoweredVal::AggregatePtr {
                ptr_local: out_ptr,
                ty: callee_ret_ty,
            }
        } else if callee_ret_ty == ResolvedTy::Unit {
            self.emit(MirStmt::Call {
                dst: None,
                callee: callee_export.into(),
                args: mir_args,
            });
            LoweredVal::Unit
        } else {
            let mty = callee_ret_ty.scalar_mir_type();
            let dst = self.fresh_local("call_v", mty);
            self.emit(MirStmt::Call {
                dst: Some(dst.clone()),
                callee: callee_export.into(),
                args: mir_args,
            });
            LoweredVal::Scalar {
                op: MirOperand::Local(dst),
                ty: callee_ret_ty,
            }
        };

        self.write_back(mut_scalar_writebacks)?;
        let mut result = None;
        if let LoweredVal::AggregatePtr { ptr_local, ty } = &result_val
            && self.index.contains_view(ty)
        {
            result = Some(ptr_local.as_str());
            // Mappings a result owns are released by the scope that receives it.
            if self.index.owns_pool(ty) && !self.index.owns_pool(&self.ret_ty) {
                let owner = self.regions.scope_origin("");
                self.regions.mark(ptr_local, owner);
            }
        }
        self.regions
            .call(&callee_name, &tmpl.decl.sig.name, flow, result);
        self.regions.resolved.insert(call_site);
        Ok(result_val)
    }

    /// Whether this code runs inside a spawned task, which can only wait by returning to its
    /// scheduler.
    fn in_task(&self) -> bool {
        self.task.is_some()
            || self
                .group_scope
                .as_ref()
                .is_some_and(|g| g.active.is_some())
    }

    /// Lowers a call that may suspend into the current task, whose frame then holds the callee's
    /// state.
    fn inline_template(
        &mut self,
        key: &str,
        tmpl: FnTemplate,
        subst: BTreeMap<String, ResolvedTy>,
        args: Vec<(MirOperand, MirType)>,
        closures: BTreeMap<String, Closure>,
        ret: ResolvedTy,
    ) -> Result<LoweredVal, LowerError> {
        let mut decl = tmpl.decl;
        if let Some(receiver) = tmpl.receiver_type
            && let Some(p @ Param::Receiver { .. }) = decl.sig.params.first_mut()
            && let Param::Receiver { mode, span } = *p
        {
            *p = Param::Named {
                mode,
                name: "self".into(),
                ty: ParamType::Type(receiver),
                span,
            };
        }
        let file = std::mem::replace(&mut self.regions.file, tmpl.file);
        let library = std::mem::replace(&mut self.channel_library, tmpl.channel_library);
        let std_code = std::mem::replace(&mut self.std_code, tmpl.std_code);
        let result = self.inline_async(key, &decl, subst, args, closures, ret);
        self.std_code = std_code;
        self.channel_library = library;
        self.regions.file = file;
        result
    }

    /// Passes a variable by reference. A scalar goes through a slot that `write_back` reads.
    fn pass_mut(
        &mut self,
        arg: &CallArg,
        ty: &ResolvedTy,
        args: &mut Vec<(MirOperand, MirType)>,
        writebacks: &mut Vec<(VarBinding, String)>,
    ) -> Result<regions::Arg, LowerError> {
        let ExprKind::Ident(vname) = &arg.expr.kind else {
            return Err(err("`mut` argument must be a variable identifier"));
        };
        let b = self
            .vars
            .get(vname)
            .cloned()
            .ok_or_else(|| err(format!("unknown mut arg `{vname}`")))?;
        let as_dyn =
            matches!(ty, ResolvedTy::DynSpec(_)) && !matches!(b.ty, ResolvedTy::DynSpec(_));
        if !as_dyn {
            Self::validate_type(ty, &b.ty)?;
        }
        let flow = self.flow_arg(&b.mir_name, ty, true, Some(vname.clone()));
        let pointer = if let ResolvedTy::DynSpec(spec_name) = ty
            && as_dyn
        {
            let value = LoweredVal::AggregatePtr {
                ptr_local: b.mir_name,
                ty: b.ty,
            };
            let LoweredVal::AggregatePtr { ptr_local, .. } =
                self.coerce_to_dyn(value, spec_name, true)?
            else {
                unreachable!()
            };
            ptr_local
        } else if ty.is_aggregate() || b.is_ptr_to_scalar {
            b.mir_name
        } else {
            let slot = self.fresh_local("mut_s", MirType::PtrI64);
            self.emit(MirStmt::StackAllocWords {
                dst: slot.clone(),
                words: 1,
            });
            let cur = self.read_var(&b);
            self.store_val_into_words(&cur, &slot, 0)?;
            writebacks.push((b, slot.clone()));
            slot
        };
        args.push((MirOperand::Local(pointer), MirType::PtrI64));
        Ok(flow)
    }

    fn write_back(
        &mut self,
        mut_scalar_writebacks: Vec<(VarBinding, String)>,
    ) -> Result<(), LowerError> {
        for (binding, slot) in mut_scalar_writebacks {
            let updated = self.load_val_from_words(&slot, 0, &binding.ty)?;
            if let LoweredVal::Scalar { op, .. } = updated {
                self.emit(MirStmt::Assign {
                    dst: binding.mir_name,
                    val: op,
                });
            }
        }

        Ok(())
    }

    fn type_arguments(&self, items: &[BracketItem]) -> Result<Vec<ResolvedTy>, LowerError> {
        items
            .iter()
            .filter(|item| !matches!(item, BracketItem::Effect(_)))
            .map(|item| match item {
                BracketItem::Type(t) => self.index.resolve_type(t, &self.subst),
                BracketItem::Expr(Expr {
                    kind: ExprKind::Ident(name),
                    span,
                }) => {
                    let ty = TypeExpr {
                        kind: TypeKind::Named {
                            path: Path {
                                segments: vec![PathSegment {
                                    name: name.clone(),
                                    sep: PathSep::None,
                                }],
                                span: *span,
                            },
                            args: vec![],
                            member: None,
                            region: None,
                        },
                        span: *span,
                    };
                    self.index.resolve_type(&ty, &self.subst)
                }
                _ => Err(err("expected a type argument")),
            })
            .collect()
    }

    #[allow(clippy::type_complexity)]
    fn extract_method_target<'e>(
        &self,
        callee: &'e Expr,
    ) -> Result<Option<(&'e Expr, String, Vec<ResolvedTy>)>, LowerError> {
        match &callee.kind {
            ExprKind::Field { target, name } => Ok(Some((target, name.clone(), Vec::new()))),
            ExprKind::Bracket { target, items } => {
                if let ExprKind::Field { target: recv, name } = &target.kind {
                    let targs = self.type_arguments(items)?;
                    return Ok(Some((recv, name.clone(), targs)));
                }
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    fn lower_pool_alloc_slice(
        &mut self,
        pool_mir: &str,
        fallible: bool,
        type_args: &[ResolvedTy],
        args: &[CallArg],
    ) -> Result<LoweredVal, LowerError> {
        if args.len() < 2 {
            return Err(err(
                "`alloc_slice`/`try_alloc_slice` requires `(len, init)` arguments",
            ));
        }
        let len_val = self.lower_expr(&args[0].expr, Some(&ResolvedTy::Int(IntKind::I64)))?;
        let LoweredVal::Scalar { op: len_op, .. } = len_val else {
            return Err(err("slice allocation length must be integer"));
        };
        let init_val = self.lower_expr(&args[1].expr, type_args.first())?;
        let elem_ty = type_args.first().cloned().unwrap_or_else(|| init_val.ty());
        Self::check_element_type(&elem_ty, &init_val)?;
        let src = self.value_region(&init_val);
        self.regions.check_backing(
            src,
            pool_mir,
            "it initializes a slice whose pool lives longer",
        );
        let width = self.element_bytes(&elem_ty)?;
        let len_loc = self.fresh_local("al_len", MirType::I64);
        self.emit(MirStmt::Assign {
            dst: len_loc.clone(),
            val: len_op,
        });
        let ok_loc = self.fresh_local("al_ok", MirType::I64);
        let ptr_ty = if elem_ty.is_f64() {
            MirType::PtrF64
        } else {
            MirType::PtrI64
        };
        let ptr_loc = self.fresh_local("al_ptr", ptr_ty);

        if elem_ty.is_f64() {
            self.emit(MirStmt::PoolAllocF64 {
                pool: pool_mir.to_string(),
                len: MirOperand::Local(len_loc.clone()),
                dst_ok: ok_loc.clone(),
                dst_ptr: ptr_loc.clone(),
                fallible,
            });
        } else if elem_ty == ResolvedTy::Int(IntKind::U8) {
            self.emit(MirStmt::PoolAllocU8 {
                pool: pool_mir.into(),
                len: MirOperand::Local(len_loc.clone()),
                dst_ok: ok_loc.clone(),
                dst_ptr: ptr_loc.clone(),
                fallible,
            });
        } else {
            let words = width / 8;
            let n = MirOperand::Local(len_loc.clone());
            let count = if words == 1 {
                n
            } else {
                let short = self.compare(n.clone(), MirCmp::Lt, MirOperand::ConstI64(0));
                let large = self.compare(
                    n.clone(),
                    MirCmp::Gt,
                    MirOperand::ConstI64(i64::MAX / width),
                );
                let invalid = self.math(MirBinOp::BitOr, short, large);
                let product = self.math(MirBinOp::Mul, n, MirOperand::ConstI64(words));
                // Set every bit on invalid input, so the allocator rejects the count.
                let mask = self.math(MirBinOp::Sub, MirOperand::ConstI64(0), invalid);
                self.math(MirBinOp::BitOr, product, mask)
            };
            self.emit(MirStmt::PoolAllocI64 {
                pool: pool_mir.to_string(),
                len: count,
                dst_ok: ok_loc.clone(),
                dst_ptr: ptr_loc.clone(),
                fallible,
            });
        }

        // Fill allocated slice elements with `init_op` when `alloc_ok != 0`
        let init_start = self.fresh_bb("al_init_start");
        let init_hdr = self.fresh_bb("al_init_hdr");
        let init_body = self.fresh_bb("al_init_body");
        let init_done = self.fresh_bb("al_init_done");
        let idx_loc = self.fresh_local("al_i", MirType::I64);

        self.terminate(MirTerminator::BranchCmp {
            lhs: MirOperand::Local(ok_loc.clone()),
            cmp: MirCmp::Ne,
            rhs: MirOperand::ConstI64(0),
            then_bb: init_start.clone(),
            else_bb: init_done.clone(),
        });

        self.start_block(init_start);
        self.emit(MirStmt::Assign {
            dst: idx_loc.clone(),
            val: MirOperand::ConstI64(0),
        });
        self.terminate(MirTerminator::Jump(init_hdr.clone()));

        self.start_block(init_hdr.clone());
        self.terminate(MirTerminator::BranchCmp {
            lhs: MirOperand::Local(idx_loc.clone()),
            cmp: MirCmp::Lt,
            rhs: MirOperand::Local(len_loc.clone()),
            then_bb: init_body.clone(),
            else_bb: init_done.clone(),
        });

        self.start_block(init_body);
        let offset = self.math(
            MirBinOp::Mul,
            MirOperand::Local(idx_loc.clone()),
            MirOperand::ConstI64(width),
        );
        let addr = self.ptr_offset(&ptr_loc, offset);
        self.store_element(&addr, &init_val, &elem_ty)?;
        self.emit(MirStmt::BinOp {
            dst: idx_loc.clone(),
            op: MirBinOp::Add,
            lhs: MirOperand::Local(idx_loc),
            rhs: MirOperand::ConstI64(1),
            nsw: true,
        });
        self.terminate(MirTerminator::Jump(init_hdr));

        self.start_block(init_done);

        let sl_ty = ResolvedTy::Slice(Box::new(elem_ty));
        if fallible {
            self.view_result(
                Self::result_bytes_ty(sl_ty),
                ok_loc,
                ptr_loc,
                len_loc,
                MirOperand::ConstI64(0),
            )
        } else {
            let sl_ptr = self.alloc_aggregate("al_sl", &sl_ty)?;
            self.emit(MirStmt::StorePtr {
                base: sl_ptr.clone(),
                idx: MirOperand::ConstI64(0),
                val: MirOperand::Local(ptr_loc),
            });
            self.emit(MirStmt::StoreI64 {
                base: sl_ptr.clone(),
                idx: MirOperand::ConstI64(1),
                val: MirOperand::Local(len_loc),
                bounds_proven: true,
            });
            Ok(LoweredVal::AggregatePtr {
                ptr_local: sl_ptr,
                ty: sl_ty,
            })
        }
    }

    fn emit_trap_if_zero(&mut self, cond: MirOperand, code: i64) {
        let ok_bb = self.fresh_bb("chk_ok");
        let trap_bb = self.fresh_bb("chk_trap");
        self.terminate(MirTerminator::BranchCmp {
            lhs: cond,
            cmp: MirCmp::Ne,
            rhs: MirOperand::ConstI64(0),
            then_bb: ok_bb.clone(),
            else_bb: trap_bb.clone(),
        });
        self.start_block(trap_bb);
        self.emit(MirStmt::Trap { code });
        self.terminate(MirTerminator::Jump(ok_bb.clone()));
        self.start_block(ok_bb);
    }

    fn peek_expr_resolved_ty(&self, expr: &Expr) -> Option<ResolvedTy> {
        match &expr.kind {
            ExprKind::Grouped(inner) => self.peek_expr_resolved_ty(inner),
            ExprKind::SelfRef => self.vars.get("self").map(|b| b.ty.clone()),
            ExprKind::Ident(n) => {
                if let Some(b) = self.vars.get(n) {
                    return Some(b.ty.clone());
                }
                if let Some((cty, _)) = self.index.consts.get(n) {
                    return self.index.resolve_type(cty, &self.subst).ok();
                }
                None
            }
            ExprKind::Path(p) => {
                let disp = p.owner_key().into_owned();
                if let Some((cty, _)) = self.index.consts.get(&disp) {
                    return self.index.resolve_type(cty, &self.subst).ok();
                }
                if p.segments.len() == 2 && matches!(p.segments[1].name.as_str(), "MIN" | "MAX") {
                    let prim = match p.segments[0].name.as_str() {
                        "i8" => Some(ResolvedTy::Int(IntKind::I8)),
                        "u8" => Some(ResolvedTy::Int(IntKind::U8)),
                        "i16" => Some(ResolvedTy::Int(IntKind::I16)),
                        "u16" => Some(ResolvedTy::Int(IntKind::U16)),
                        "i32" => Some(ResolvedTy::Int(IntKind::I32)),
                        "u32" => Some(ResolvedTy::Int(IntKind::U32)),
                        "i64" => Some(ResolvedTy::Int(IntKind::I64)),
                        "u64" => Some(ResolvedTy::Int(IntKind::U64)),
                        "isize" => Some(ResolvedTy::Int(IntKind::Isize)),
                        "usize" => Some(ResolvedTy::Int(IntKind::Usize)),
                        "i128" => Some(ResolvedTy::I128),
                        "u128" => Some(ResolvedTy::U128),
                        "f32" => Some(ResolvedTy::F32),
                        "f64" => Some(ResolvedTy::F64),
                        _ => None,
                    };
                    if prim.is_some() {
                        return prim;
                    }
                }
                None
            }
            ExprKind::Field { target, name } => {
                let parent = self.peek_expr_resolved_ty(target)?;
                self.field_offset_and_ty(&parent, name)
                    .ok()
                    .map(|(_, ty)| ty)
            }
            _ => None,
        }
    }

    /// The type of an expression that reads a slice element. Unlike a place, it cannot be
    /// assigned through, so callers that need an address must not use this.
    fn peek_element_ty(&self, expr: &Expr) -> Option<ResolvedTy> {
        match &expr.kind {
            ExprKind::Grouped(inner) => self.peek_element_ty(inner),
            ExprKind::Bracket { target, .. } => match self
                .peek_expr_resolved_ty(target)
                .or_else(|| self.peek_element_ty(target))?
            {
                ResolvedTy::Slice(elem) => Some(*elem),
                _ => None,
            },
            ExprKind::Field { target, name } => {
                let parent = self.peek_element_ty(target)?;
                self.field_offset_and_ty(&parent, name)
                    .ok()
                    .map(|(_, ty)| ty)
            }
            _ => None,
        }
    }

    fn argument_type(&self, expr: &Expr) -> Option<ResolvedTy> {
        match &expr.kind {
            ExprKind::Grouped(x) => self.argument_type(x),
            ExprKind::Unary {
                op: UnaryOp::Neg | UnaryOp::BitNot,
                expr: inner,
            } => self.argument_type(inner),
            ExprKind::Cast { ty, .. } => self.index.resolve_type(ty, &self.subst).ok(),
            ExprKind::BoolLit(_) => Some(ResolvedTy::Int(IntKind::Bool)),
            ExprKind::FloatLit(_) => Some(ResolvedTy::F64),
            ExprKind::StringLit(_) => Some(ResolvedTy::Str),
            ExprKind::Call { callee, .. } => {
                let name = match &callee.kind {
                    ExprKind::Ident(name) => self.index.callable_key(name).ok()?,
                    ExprKind::Path(path) => self.function_key(path).ok()?,
                    _ => return None,
                };
                let sig = &self.index.fns.get(&name)?.decl.sig;
                self.index
                    .resolve_type(sig.ret_type.as_ref()?, &BTreeMap::new())
                    .ok()
            }
            _ => self.peek_expr_resolved_ty(expr),
        }
    }

    fn coerce_to_dyn(
        &mut self,
        val: LoweredVal,
        spec_name: &str,
        in_place: bool,
    ) -> Result<LoweredVal, LowerError> {
        let LoweredVal::AggregatePtr {
            ptr_local,
            ty:
                ResolvedTy::Struct {
                    name: sname,
                    type_args,
                },
        } = val
        else {
            return Err(err(format!(
                "cannot coerce non-struct value to `dyn {spec_name}`"
            )));
        };
        let tag = self.index.dyn_type_tag(spec_name, &sname)?;
        let data_ptr = if in_place {
            ptr_local
        } else {
            let sty = ResolvedTy::Struct {
                name: sname,
                type_args,
            };
            let copy = self.alloc_aggregate("dyn_val", &sty)?;
            self.store_val_into_words(&LoweredVal::AggregatePtr { ptr_local, ty: sty }, &copy, 0)?;
            // The copy is a stack slot of this function, whichever block it is made in.
            let owner = self
                .regions
                .scope_origin_at(1, "a copy on this function's stack");
            self.regions.mark(&copy, owner);
            copy
        };
        let dty = ResolvedTy::DynSpec(spec_name.to_string());
        let fat = self.alloc_aggregate("dyn_fat", &dty)?;
        if in_place {
            self.regions.alias(&fat, &data_ptr);
        }
        self.emit(MirStmt::StoreI64 {
            base: fat.clone(),
            idx: MirOperand::ConstI64(0),
            val: MirOperand::ConstI64(tag),
            bounds_proven: true,
        });
        self.emit(MirStmt::StorePtr {
            base: fat.clone(),
            idx: MirOperand::ConstI64(1),
            val: MirOperand::Local(data_ptr),
        });
        Ok(LoweredVal::AggregatePtr {
            ptr_local: fat,
            ty: dty,
        })
    }

    fn lower_pool_alloc_box(
        &mut self,
        pool_mir: &str,
        fallible: bool,
        type_args: &[ResolvedTy],
        args: &[CallArg],
        expected: Option<&ResolvedTy>,
    ) -> Result<LoweredVal, LowerError> {
        let val_arg = args
            .first()
            .ok_or_else(|| err("`alloc_box`/`try_alloc_box` requires value argument"))?;
        let val = self.lower_expr(&val_arg.expr, None)?;
        let LoweredVal::AggregatePtr {
            ptr_local: src_ptr,
            ty:
                ResolvedTy::Struct {
                    name: sname,
                    type_args: stargs,
                },
        } = val
        else {
            return Err(err("`Box[dyn Spec]` allocation requires a struct value"));
        };
        let spec_name = match type_args.first() {
            Some(ResolvedTy::DynSpec(s)) => s.clone(),
            _ => match expected {
                Some(ResolvedTy::DynSpec(s)) => s.clone(),
                Some(ResolvedTy::Enum { name, type_args })
                    if name == "Result"
                        && matches!(type_args.first(), Some(ResolvedTy::DynSpec(_))) =>
                {
                    let ResolvedTy::DynSpec(s) = &type_args[0] else {
                        unreachable!()
                    };
                    s.clone()
                }
                _ => {
                    return Err(err(
                        "`alloc_box[dyn Spec]` requires explicit `dyn Spec` type target",
                    ));
                }
            },
        };
        let tag = self.index.dyn_type_tag(&spec_name, &sname)?;
        let sty = ResolvedTy::Struct {
            name: sname,
            type_args: stargs,
        };
        let words = self.index.word_count(&sty)?.max(1);

        let ok_loc = self.fresh_local("box_ok", MirType::I64);
        let box_ptr = self.fresh_local("box_ptr", MirType::PtrI64);
        self.emit(MirStmt::PoolAllocI64 {
            pool: pool_mir.to_string(),
            len: MirOperand::ConstI64(words as i64),
            dst_ok: ok_loc.clone(),
            dst_ptr: box_ptr.clone(),
            fallible,
        });

        let cp_bb = self.fresh_bb("box_cp");
        let after_bb = self.fresh_bb("box_after");
        self.terminate(MirTerminator::BranchCmp {
            lhs: MirOperand::Local(ok_loc.clone()),
            cmp: MirCmp::Ne,
            rhs: MirOperand::ConstI64(0),
            then_bb: cp_bb.clone(),
            else_bb: after_bb.clone(),
        });
        self.start_block(cp_bb);
        self.store_val_into_words(
            &LoweredVal::AggregatePtr {
                ptr_local: src_ptr,
                ty: sty,
            },
            &box_ptr,
            0,
        )?;
        self.terminate(MirTerminator::Jump(after_bb.clone()));
        self.start_block(after_bb);

        let dty = ResolvedTy::DynSpec(spec_name);
        if fallible {
            let res_ty = ResolvedTy::Enum {
                name: "Result".into(),
                type_args: vec![
                    dty,
                    ResolvedTy::Enum {
                        name: "PoolFull".into(),
                        type_args: vec![],
                    },
                ],
            };
            let res_ptr = self.alloc_aggregate("box_res", &res_ty)?;
            self.emit(MirStmt::StoreI64 {
                base: res_ptr.clone(),
                idx: MirOperand::ConstI64(0),
                val: MirOperand::Local(ok_loc),
                bounds_proven: true,
            });
            self.emit(MirStmt::StoreI64 {
                base: res_ptr.clone(),
                idx: MirOperand::ConstI64(1),
                val: MirOperand::ConstI64(tag),
                bounds_proven: true,
            });
            self.emit(MirStmt::StorePtr {
                base: res_ptr.clone(),
                idx: MirOperand::ConstI64(2),
                val: MirOperand::Local(box_ptr),
            });
            Ok(LoweredVal::AggregatePtr {
                ptr_local: res_ptr,
                ty: res_ty,
            })
        } else {
            self.emit_trap_if_zero(MirOperand::Local(ok_loc), 104);
            let fat = self.alloc_aggregate("box_fat", &dty)?;
            self.emit(MirStmt::StoreI64 {
                base: fat.clone(),
                idx: MirOperand::ConstI64(0),
                val: MirOperand::ConstI64(tag),
                bounds_proven: true,
            });
            self.emit(MirStmt::StorePtr {
                base: fat.clone(),
                idx: MirOperand::ConstI64(1),
                val: MirOperand::Local(box_ptr),
            });
            Ok(LoweredVal::AggregatePtr {
                ptr_local: fat,
                ty: dty,
            })
        }
    }

    fn lower_dyn_method_call(
        &mut self,
        recv_expr: &Expr,
        spec_name: &str,
        method_name: &str,
        args: &[CallArg],
    ) -> Result<LoweredVal, LowerError> {
        let call_site = (self.regions.at.start, self.regions.at.end);
        let impls = self.index.dyn_implementors(spec_name);
        if impls.is_empty() {
            return Err(err(format!(
                "no concrete implementors found for `dyn {spec_name}`"
            )));
        }
        let spec_sig = self
            .index
            .specs
            .get(spec_name)
            .and_then(|ms| ms.iter().find(|s| s.name == method_name))
            .cloned()
            .or_else(|| {
                let fk = self
                    .index
                    .methods
                    .get(&(impls[0].clone(), method_name.to_string()))?;
                self.index.fns.get(fk).map(|t| t.decl.sig.clone())
            })
            .ok_or_else(|| err(format!("`spec {spec_name}` has no method `{method_name}`")))?;

        let rv = self.lower_expr(recv_expr, None)?;
        let LoweredVal::AggregatePtr {
            ptr_local: fat_ptr, ..
        } = rv
        else {
            return Err(err("`dyn` dispatch requires fat-pointer receiver"));
        };
        let tag_loc = self.fresh_local("dyn_tag", MirType::I64);
        let data_ptr = self.fresh_local("dyn_data", MirType::PtrI64);
        self.regions.alias(&data_ptr, &fat_ptr);
        let mut flow = vec![regions::Arg {
            local: Some(self.regions.id(&fat_ptr)),
            place: regions::Place::Copy,
            name: regions::value_name(recv_expr),
        }];
        self.emit(MirStmt::LoadI64 {
            dst: tag_loc.clone(),
            base: fat_ptr.clone(),
            idx: MirOperand::ConstI64(0),
            bounds_proven: true,
        });
        self.emit(MirStmt::LoadPtr {
            dst: data_ptr.clone(),
            base: fat_ptr,
            idx: MirOperand::ConstI64(1),
        });

        let empty_subst = BTreeMap::new();
        let mut extra_args: Vec<(MirOperand, MirType)> = Vec::new();
        let mut writebacks = Vec::new();
        for (p, a) in spec_sig.params.iter().skip(1).zip(args.iter()) {
            let Param::Named { mode, ty, .. } = p else {
                continue;
            };
            match ty {
                ParamType::StackPool => {
                    let pmir = self.extract_pool_arg(a, method_name)?;
                    flow.push(self.flow_arg(&pmir, &ResolvedTy::StackPool, true, None));
                    extra_args.push((MirOperand::Local(pmir), MirType::PoolPtr));
                }
                ParamType::Type(te) => {
                    let pty = self.index.resolve_type(te, &empty_subst)?;
                    if *mode == ParamMode::Mut {
                        flow.push(self.pass_mut(a, &pty, &mut extra_args, &mut writebacks)?);
                    } else {
                        let av = self.lower_expr(&a.expr, Some(&pty))?;
                        if pty.is_aggregate() {
                            let cp = self.alloc_aggregate("darg_cp", &pty)?;
                            self.store_val_into_words(&av, &cp, 0)?;
                            let name = regions::value_name(&a.expr);
                            flow.push(self.flow_arg(&cp, &pty, false, name));
                            extra_args.push((MirOperand::Local(cp), MirType::PtrI64));
                        } else if let LoweredVal::Scalar { op, .. } = self.snapshot(av)? {
                            flow.push(regions::Arg::scalar());
                            extra_args.push((op, pty.scalar_mir_type()));
                        } else {
                            return Err(err("expected scalar argument"));
                        }
                    }
                }
            }
        }

        let ret_ty = match &spec_sig.ret_type {
            Some(rt) => self.index.resolve_type(rt, &empty_subst)?,
            None => ResolvedTy::Unit,
        };
        let agg_ret_ptr = if ret_ty.is_aggregate() {
            Some(self.alloc_aggregate("dyn_ret_agg", &ret_ty)?)
        } else {
            None
        };
        let scalar_ret_loc = if !ret_ty.is_aggregate() && ret_ty != ResolvedTy::Unit {
            Some(self.fresh_local("dyn_ret_v", ret_ty.scalar_mir_type()))
        } else {
            None
        };

        let join_bb = self.fresh_bb("dyn_join");
        let mut next_chk = self.fresh_bb("dyn_chk_0");
        self.terminate(MirTerminator::Jump(next_chk.clone()));

        for (i, sname) in impls.iter().enumerate() {
            let fn_key = self
                .index
                .methods
                .get(&(sname.clone(), method_name.to_string()))
                .cloned()
                .ok_or_else(|| {
                    err(format!(
                        "struct `{sname}` missing method `{method_name}` for `dyn {spec_name}`"
                    ))
                })?;
            let tmpl = self.index.fns.get(&fn_key).cloned();
            if let Some(tmpl) = &tmpl
                && !self.index.same_shape(&spec_sig, &tmpl.decl.sig)?
            {
                return Err(err(format!(
                    "`{method_name}` of `{sname}` has other parameter or return types than `{spec_name}` declares"
                ))
                .code(LowerError::TYPE));
            }
            let call_bb = self.fresh_bb(&format!("dyn_call_{sname}"));
            let fail_bb = self.fresh_bb(&format!("dyn_chk_{}", i + 1));

            self.start_block(next_chk);
            self.terminate(MirTerminator::BranchCmp {
                lhs: MirOperand::Local(tag_loc.clone()),
                cmp: MirCmp::Eq,
                rhs: MirOperand::ConstI64((i + 1) as i64),
                then_bb: call_bb.clone(),
                else_bb: fail_bb.clone(),
            });

            self.start_block(call_bb);
            let mut call_args = Vec::with_capacity(1 + extra_args.len() + 1);
            call_args.push((MirOperand::Local(data_ptr.clone()), MirType::PtrI64));
            call_args.extend(extra_args.clone());
            if let Some(tmpl) = tmpl
                && self.in_task()
                && closures::decl_has_direct_async(&tmpl.decl)
            {
                if self.inlining(&fn_key) {
                    return Err(err(format!(
                        "`{method_name}` of `{sname}` waits on another `dyn {spec_name}`, which could be `{sname}` again, so its task has no largest size; call the inner value through a type parameter instead of `dyn`"
                    )));
                }
                let value = self.inline_template(
                    &fn_key,
                    tmpl,
                    BTreeMap::new(),
                    call_args,
                    BTreeMap::new(),
                    ret_ty.clone(),
                )?;
                if let Some(out) = &agg_ret_ptr {
                    self.store_val_into_words(&value, out, 0)?;
                } else if let (Some(dst), LoweredVal::Scalar { op, .. }) = (&scalar_ret_loc, value)
                {
                    self.emit(MirStmt::Assign {
                        dst: dst.clone(),
                        val: op,
                    });
                }
                self.terminate(MirTerminator::Jump(join_bb.clone()));
                next_chk = fail_bb;
                continue;
            }
            let callee_export = self
                .index
                .enqueue_mono(fn_key, Vec::new(), BTreeMap::new(), None);
            let result = agg_ret_ptr
                .as_deref()
                .filter(|_| self.index.contains_view(&ret_ty));
            self.regions
                .call(&callee_export, method_name, flow.clone(), result);
            if let Some(ref out_p) = agg_ret_ptr {
                call_args.push((MirOperand::Local(out_p.clone()), MirType::PtrI64));
                self.emit(MirStmt::Call {
                    dst: None,
                    callee: callee_export.into(),
                    args: call_args,
                });
            } else if let Some(ref sdst) = scalar_ret_loc {
                self.emit(MirStmt::Call {
                    dst: Some(sdst.clone()),
                    callee: callee_export.into(),
                    args: call_args,
                });
            } else {
                self.emit(MirStmt::Call {
                    dst: None,
                    callee: callee_export.into(),
                    args: call_args,
                });
            }
            self.terminate(MirTerminator::Jump(join_bb.clone()));
            next_chk = fail_bb;
        }

        // Unreachable invalid tag fallback traps with code 103
        self.start_block(next_chk);
        self.emit(MirStmt::Trap { code: 103 });
        self.terminate(MirTerminator::Jump(join_bb.clone()));

        self.start_block(join_bb);
        self.regions.resolved.insert(call_site);
        self.write_back(writebacks)?;
        if let Some(ptr) = agg_ret_ptr {
            Ok(LoweredVal::AggregatePtr {
                ptr_local: ptr,
                ty: ret_ty,
            })
        } else if let Some(loc) = scalar_ret_loc {
            Ok(LoweredVal::Scalar {
                op: MirOperand::Local(loc),
                ty: ret_ty,
            })
        } else {
            Ok(LoweredVal::Unit)
        }
    }

    fn lower_ffi_call(&mut self, sig: &FnSig, args: &[CallArg]) -> Result<LoweredVal, LowerError> {
        if sig.params.len() != args.len() {
            return Err(err(format!(
                "FFI call to `{}` passes {} arguments but the C signature takes {}",
                sig.name,
                args.len(),
                sig.params.len()
            )));
        }
        self.index.used_externs.insert(sig.name.clone());
        let empty_subst = BTreeMap::new();
        let mut mir_args = Vec::with_capacity(args.len());
        for (p, a) in sig.params.iter().zip(args.iter()) {
            let Param::Named {
                ty: ParamType::Type(te),
                ..
            } = p
            else {
                return Err(err("FFI parameters must be typed C ABI values"));
            };
            let pty = self.index.resolve_type(te, &empty_subst)?;
            if !is_c_abi_ty(&pty, false) {
                return Err(err("FFI call currently supports scalar C ABI arguments"));
            }
            let av = self.lower_expr(&a.expr, Some(&pty))?;
            if let LoweredVal::Scalar { op, .. } = av {
                mir_args.push((op, pty.scalar_mir_type()));
            } else {
                return Err(err("FFI call currently supports scalar C ABI arguments"));
            }
        }
        let ret_ty = match &sig.ret_type {
            Some(rt) => self.index.resolve_type(rt, &empty_subst)?,
            None => ResolvedTy::Unit,
        };
        if !is_c_abi_ty(&ret_ty, true) {
            return Err(err(
                "FFI call currently supports scalar C ABI returns or unit",
            ));
        }
        let wrapper_name = ffi_wrapper_symbol(&sig.name);
        if ret_ty == ResolvedTy::Unit {
            self.emit(MirStmt::Call {
                dst: None,
                callee: wrapper_name.into(),
                args: mir_args,
            });
            Ok(LoweredVal::Unit)
        } else {
            let dst = self.fresh_local("ffi_r", ret_ty.scalar_mir_type());
            self.emit(MirStmt::Call {
                dst: Some(dst.clone()),
                callee: wrapper_name.into(),
                args: mir_args,
            });
            Ok(LoweredVal::Scalar {
                op: MirOperand::Local(dst),
                ty: ret_ty,
            })
        }
    }
}

/// The symbol of the guarded wrapper for C function `name`. A Trout function exports as
/// `trout_<name>` and identifiers have no `.`, so no user function can collide with it.
fn ffi_wrapper_symbol(name: &str) -> String {
    format!("trout.ffi.{name}")
}

/// Whether `ty` is a scalar that crosses the C ABI by value (or unit, for returns).
fn is_c_abi_ty(ty: &ResolvedTy, allow_unit: bool) -> bool {
    match ty {
        ResolvedTy::Int(_) | ResolvedTy::F32 | ResolvedTy::F64 => true,
        ResolvedTy::Unit => allow_unit,
        _ => false,
    }
}

/// The exact C type a scalar has at the foreign boundary. Every scalar Trout accepts in a
/// `trusted extern` maps here; anything else is a lowering error rather than a silent widening.
fn c_abi_ty(ty: &ResolvedTy) -> Result<CAbiTy, LowerError> {
    Ok(match ty {
        ResolvedTy::Unit => CAbiTy::Void,
        ResolvedTy::F32 => CAbiTy::F32,
        ResolvedTy::F64 => CAbiTy::F64,
        ResolvedTy::Int(kind) => match kind {
            IntKind::Bool => CAbiTy::Bool,
            IntKind::I8 => CAbiTy::I8,
            IntKind::I16 => CAbiTy::I16,
            IntKind::I32 => CAbiTy::I32,
            IntKind::I64 | IntKind::Isize => CAbiTy::I64,
            IntKind::U8 => CAbiTy::U8,
            IntKind::U16 => CAbiTy::U16,
            IntKind::U32 => CAbiTy::U32,
            IntKind::U64 | IntKind::Usize => CAbiTy::U64,
        },
        _ => return Err(err("type has no C ABI scalar representation")),
    })
}

/// Synthesizes a `MirExternFn` C import and a contract-guarded `trout_ffi_{name}` wrapper
/// that enforces executable `req` clauses (trap `101`) before calling C and `ens` clauses
/// (trap `102`) on the returned value after C completes.
fn synthesize_ffi_wrapper(
    sig: &FnSig,
    c_symbol: &str,
    index: &mut WorkspaceIndex,
) -> Result<(MirExternFn, MirFn), LowerError> {
    let empty_subst = BTreeMap::new();
    let ret_ty = match &sig.ret_type {
        Some(rt) => index.resolve_type(rt, &empty_subst)?,
        None => ResolvedTy::Unit,
    };
    // The C import has no implicit Trout out pointer. Never silently
    // reinterpret a by-value aggregate as a scalar machine pointer.
    if !is_c_abi_ty(&ret_ty, true) {
        return Err(err(
            "FFI call currently supports scalar C ABI returns or unit",
        ));
    }
    let mir_ret_ty = ret_ty.scalar_mir_type();

    let mut params = Vec::new();
    let mut ext_param_tys = Vec::new();
    let mut c_params = Vec::new();
    let mut vars = BTreeMap::new();
    let mut locals = BTreeMap::new();
    let mut entry_stmts = Vec::new();
    let mut fwd_args = Vec::new();

    for p in &sig.params {
        let Param::Named {
            name,
            ty: ParamType::Type(te),
            ..
        } = p
        else {
            return Err(err("FFI signature requires named typed parameters"));
        };
        let pty = index.resolve_type(te, &empty_subst)?;
        if !is_c_abi_ty(&pty, false) {
            return Err(err("FFI call currently supports scalar C ABI arguments"));
        }
        let mty = pty.scalar_mir_type();
        ext_param_tys.push(mty);
        c_params.push(c_abi_ty(&pty)?);
        params.push(MirParam {
            name: name.clone(),
            ty: mty,
            readonly: true,
            noalias: NoAliasJustification::None,
        });
        let loc = format!("p_{name}");
        locals.insert(loc.clone(), mty);
        entry_stmts.push(MirStmt::Assign {
            dst: loc.clone(),
            val: MirOperand::Local(name.clone()),
        });
        fwd_args.push((MirOperand::Local(loc.clone()), mty));
        vars.insert(
            name.clone(),
            VarBinding {
                mir_name: loc,
                ty: pty,
                is_ptr_to_scalar: false,
            },
        );
    }

    let mut lowerer = FnLowerer {
        index,
        subst: empty_subst,
        channel_library: false,
        std_code: false,
        variant_heads: BTreeMap::new(),
        capture_context: sig.name.clone(),
        ret_ty: ret_ty.clone(),
        ret_out_ptr: None,
        locals,
        vars,
        closures: BTreeMap::new(),
        blocks: Vec::new(),
        cur_label: "entry".to_string(),
        cur_stmts: entry_stmts,
        terminated: false,
        tmp_id: 0,
        bb_id: 0,
        regions: Regions::default(),
        task: None,
        inline: Vec::new(),
        group_scope: None,
        loop_stack: Vec::new(),
        ens_guards: Vec::new(),
    };

    // 1. Check executable `req` guards BEFORE invoking foreign C symbol (trap 101).
    for c in &sig.contracts {
        if c.kind == ContractKind::Req {
            let cv = lowerer.lower_expr(&c.expr, Some(&ResolvedTy::Int(IntKind::Bool)))?;
            let LoweredVal::Scalar { op, .. } = cv else {
                return Err(err("FFI `req` contract must evaluate to a boolean"));
            };
            lowerer.emit_trap_if_zero(op, 101);
        }
    }

    // 2. Call the raw foreign C symbol `@<sig.name>`.
    let ret_val_local = if ret_ty == ResolvedTy::Unit {
        lowerer.emit(MirStmt::Call {
            dst: None,
            callee: c_symbol.to_owned().into(),
            args: fwd_args,
        });
        None
    } else {
        let rloc = lowerer.fresh_local("ffi_ret", mir_ret_ty);
        lowerer.emit(MirStmt::Call {
            dst: Some(rloc.clone()),
            callee: c_symbol.to_owned().into(),
            args: fwd_args,
        });
        lowerer.vars.insert(
            "ret".to_string(),
            VarBinding {
                mir_name: rloc.clone(),
                ty: ret_ty.clone(),
                is_ptr_to_scalar: false,
            },
        );
        Some(rloc)
    };

    // 3. Check executable `ens` guards AFTER C returns (trap 102).
    for c in &sig.contracts {
        if c.kind == ContractKind::Ens {
            let cv = lowerer.lower_expr(&c.expr, Some(&ResolvedTy::Int(IntKind::Bool)))?;
            let LoweredVal::Scalar { op, .. } = cv else {
                return Err(err("FFI `ens` contract must evaluate to a boolean"));
            };
            lowerer.emit_trap_if_zero(op, 102);
        }
    }

    if let Some(rloc) = ret_val_local {
        lowerer.terminate(MirTerminator::ReturnVal(MirOperand::Local(rloc)));
    } else {
        lowerer.terminate(MirTerminator::Return);
    }

    let locals_out = lowerer.locals.clone();
    let blocks = lowerer.finish();

    let ext_decl = MirExternFn {
        name: c_symbol.to_owned(),
        params: ext_param_tys,
        ret_ty: mir_ret_ty,
        c_abi: Some(CAbiSig {
            params: c_params,
            ret: c_abi_ty(&ret_ty)?,
        }),
    };
    let wrapper = MirFn {
        name: format!("ffi::{}", sig.name),
        export_name: ffi_wrapper_symbol(&sig.name),
        params,
        ret_ty: mir_ret_ty,
        locals: locals_out,
        blocks,
        proven_verified: false,
        exported: false,
    };
    Ok((ext_decl, wrapper))
}

fn lower_single_fn(
    tmpl: &FnTemplate,
    export_name: &str,
    subst: &BTreeMap<String, ResolvedTy>,
    closure_bindings: &BTreeMap<String, Closure>,
    index: &mut WorkspaceIndex,
) -> Result<MirFn, LowerError> {
    let sig = &tmpl.decl.sig;
    let ret_ty = match &sig.ret_type {
        Some(rt) => index.resolve_type(rt, subst)?,
        None => ResolvedTy::Unit,
    };

    // A dot cannot occur in a source identifier, so a parameter never takes the name of a
    // generated local or block label.
    let arg = |name: &str| format!("arg.{name}");
    let mut params = Vec::new();
    let mut vars = BTreeMap::new();
    let mut locals = BTreeMap::new();
    let mut entry_stmts = Vec::new();

    for p in &sig.params {
        match p {
            Param::Receiver { mode, .. } => {
                let receiver_type = tmpl
                    .receiver_type
                    .as_ref()
                    .ok_or_else(|| err("method receiver missing struct type"))?;
                let is_mut = *mode == ParamMode::Mut;
                params.push(MirParam {
                    name: "self_ptr".into(),
                    ty: MirType::PtrI64,
                    readonly: !is_mut,
                    noalias: if is_mut {
                        NoAliasJustification::MvsExclusiveMut
                    } else {
                        NoAliasJustification::None
                    },
                });
                let self_ty = index.resolve_type(receiver_type, subst)?;
                let is_ptr_to_scalar = !self_ty.is_aggregate();
                vars.insert(
                    "self".into(),
                    VarBinding {
                        mir_name: "self_ptr".into(),
                        ty: self_ty,
                        is_ptr_to_scalar,
                    },
                );
            }
            Param::Named {
                mode,
                name,
                ty: ParamType::StackPool,
                ..
            } => {
                let is_mut = *mode == ParamMode::Mut;
                params.push(MirParam {
                    name: arg(name),
                    ty: MirType::PoolPtr,
                    readonly: !is_mut,
                    noalias: NoAliasJustification::DisjointStackPool,
                });
                vars.insert(
                    name.clone(),
                    VarBinding {
                        mir_name: arg(name),
                        ty: ResolvedTy::StackPool,
                        is_ptr_to_scalar: false,
                    },
                );
            }
            Param::Named {
                mode,
                name,
                ty: ParamType::Type(te),
                ..
            } => {
                let pty = index.resolve_type(te, subst)?;
                if pty == ResolvedTy::FnClosure {
                    continue; // bound statically in `closure_bindings`
                }
                if pty.is_aggregate() {
                    let is_mut = *mode == ParamMode::Mut;
                    params.push(MirParam {
                        name: arg(name),
                        ty: MirType::PtrI64,
                        readonly: !is_mut,
                        noalias: if is_mut {
                            NoAliasJustification::MvsExclusiveMut
                        } else {
                            NoAliasJustification::None
                        },
                    });
                    vars.insert(
                        name.clone(),
                        VarBinding {
                            mir_name: arg(name),
                            ty: pty,
                            is_ptr_to_scalar: false,
                        },
                    );
                } else if *mode == ParamMode::Mut {
                    params.push(MirParam {
                        name: arg(name),
                        ty: MirType::PtrI64,
                        readonly: false,
                        noalias: NoAliasJustification::MvsExclusiveMut,
                    });
                    vars.insert(
                        name.clone(),
                        VarBinding {
                            mir_name: arg(name),
                            ty: pty,
                            is_ptr_to_scalar: true,
                        },
                    );
                } else {
                    let mty = pty.scalar_mir_type();
                    params.push(MirParam {
                        name: arg(name),
                        ty: mty,
                        readonly: true,
                        noalias: NoAliasJustification::None,
                    });
                    let loc = format!("p_{name}");
                    locals.insert(loc.clone(), mty);
                    entry_stmts.push(MirStmt::Assign {
                        dst: loc.clone(),
                        val: MirOperand::Local(arg(name)),
                    });
                    vars.insert(
                        name.clone(),
                        VarBinding {
                            mir_name: loc,
                            ty: pty,
                            is_ptr_to_scalar: false,
                        },
                    );
                }
            }
        }
    }

    for c in closure_bindings.values() {
        c.visit_captures(&mut |capture| {
            params.push(MirParam {
                name: capture.mir_name.clone(),
                ty: MirType::PtrI64,
                readonly: false,
                noalias: NoAliasJustification::None,
            });
        });
    }

    if index.owns_pool(&ret_ty) {
        params.push(MirParam {
            name: "out_owner".into(),
            ty: MirType::PtrI64,
            readonly: false,
            noalias: NoAliasJustification::None,
        });
    }
    let (mir_ret_ty, ret_out_ptr) = if ret_ty.is_aggregate() {
        let out_name = "out_ret".to_string();
        params.push(MirParam {
            name: out_name.clone(),
            ty: MirType::PtrI64,
            readonly: false,
            noalias: NoAliasJustification::FreshCallerOutSlot,
        });
        (MirType::Unit, Some(out_name))
    } else {
        (ret_ty.scalar_mir_type(), None)
    };

    let mut lowerer = FnLowerer {
        index,
        subst: subst.clone(),
        channel_library: tmpl.channel_library,
        std_code: tmpl.std_code,
        variant_heads: BTreeMap::new(),
        capture_context: export_name.to_owned(),
        ret_ty: ret_ty.clone(),
        ret_out_ptr,
        locals,
        vars,
        closures: closure_bindings.clone(),
        blocks: Vec::new(),
        cur_label: "entry".to_string(),
        cur_stmts: entry_stmts,
        terminated: false,
        tmp_id: 0,
        bb_id: 0,
        regions: Regions::default(),
        task: None,
        inline: Vec::new(),
        group_scope: None,
        loop_stack: Vec::new(),
        ens_guards: Vec::new(),
    };

    lowerer.regions.file = tmpl.file;
    for (i, p) in params.iter().enumerate() {
        lowerer.regions.id(&p.name);
        let ty = lowerer
            .vars
            .values()
            .find(|v| v.mir_name == p.name)
            .map(|v| v.ty.clone());
        if let Some(ty) = ty {
            if !lowerer.index.holds_views(&ty) {
                lowerer.regions.seal(i);
            }
            if !lowerer.index.owns_resources(&ty) {
                lowerer.regions.disown(i);
            }
        }
    }
    if tmpl.unverified {
        for c in &sig.contracts {
            match c.kind {
                ContractKind::Req => {
                    let cv = lowerer.lower_expr(&c.expr, Some(&ResolvedTy::Int(IntKind::Bool)))?;
                    let LoweredVal::Scalar { op, .. } = cv else {
                        return Err(err("`req` contract must evaluate to a boolean"));
                    };
                    lowerer.emit_trap_if_zero(op, 101);
                }
                ContractKind::Ens => lowerer.ens_guards.push(c.expr.clone()),
                _ => {}
            }
        }
    }
    let body = &tmpl.decl.body;
    lowerer.regions.at = body.tail.as_ref().map_or(body.span, |tail| tail.span);
    let body_val = lowerer.lower_block(body, Some(&ret_ty))?;
    if !lowerer.terminated {
        lowerer.emit_return_val(body_val)?;
    }
    let locals_out = lowerer.locals.clone();
    let result = lowerer.ret_out_ptr.clone();
    let tape = lowerer
        .regions
        .finish(export_name, &tmpl.qname, &params, result.as_deref());
    lowerer.index.tapes.push(tape);
    let blocks = lowerer.finish();

    Ok(MirFn {
        name: tmpl.qname.clone(),
        export_name: export_name.to_string(),
        params,
        ret_ty: mir_ret_ty,
        locals: locals_out,
        blocks,
        proven_verified: tmpl.proven,
        exported: false,
    })
}

fn binop_to_cmp(op: BinOp) -> Option<MirCmp> {
    match op {
        BinOp::Eq => Some(MirCmp::Eq),
        BinOp::Ne => Some(MirCmp::Ne),
        BinOp::Lt => Some(MirCmp::Lt),
        BinOp::Le => Some(MirCmp::Le),
        BinOp::Gt => Some(MirCmp::Gt),
        BinOp::Ge => Some(MirCmp::Ge),
        _ => None,
    }
}

fn assign_to_binop(op: AssignOp) -> BinOp {
    match op {
        AssignOp::PlusEq => BinOp::Add,
        AssignOp::MinusEq => BinOp::Sub,
        AssignOp::StarEq => BinOp::Mul,
        AssignOp::SlashEq => BinOp::Div,
        AssignOp::Eq => unreachable!(),
    }
}

fn stored_function() -> LowerError {
    err(trout_check::stored_functions::STORED_FUNCTION).code(LowerError::STORED_FUNCTION)
}

fn err(msg: impl Into<String>) -> LowerError {
    LowerError::new(msg)
}

/// Spans of the expressions whose value `expr` evaluates to: itself, and through groups,
/// block tails, `if` branches and `match` arms.
fn value_spans(expr: &Expr, out: &mut Vec<(usize, usize)>) {
    out.push((expr.span.start, expr.span.end));
    match &expr.kind {
        ExprKind::Grouped(x) => value_spans(x, out),
        ExprKind::Block(b) => {
            if let Some(t) = &b.tail {
                value_spans(t, out);
            }
        }
        ExprKind::If {
            then_branch,
            else_branch,
            ..
        } => {
            if let Some(t) = &then_branch.tail {
                value_spans(t, out);
            }
            if let Some(e) = else_branch {
                value_spans(e, out);
            }
        }
        ExprKind::Match { arms, .. } => {
            for arm in arms {
                value_spans(&arm.body, out);
            }
        }
        _ => {}
    }
}
