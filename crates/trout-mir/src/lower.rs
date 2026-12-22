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

use crate::{
    LowerError, MirBinOp, MirBlock, MirCmp, MirFn, MirOperand, MirParam, MirStmt, MirTerminator,
    MirType, NoAliasJustification,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use trout_syntax::ast::*;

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
    F64,
    StrLit,
    StackPool,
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

impl ResolvedTy {
    pub fn is_aggregate(&self) -> bool {
        matches!(
            self,
            Self::Struct { .. } | Self::Enum { .. } | Self::Slice(_)
        ) || matches!(self, Self::Tuple(es) if !es.is_empty())
    }

    pub fn is_f64(&self) -> bool {
        matches!(self, Self::F64)
    }

    pub fn int_kind(&self) -> Option<IntKind> {
        match self {
            Self::Int(k) => Some(*k),
            _ => None,
        }
    }

    pub fn mangle(&self) -> String {
        match self {
            Self::Unit => "unit".into(),
            Self::Int(k) => k.mangle().into(),
            Self::F64 => "f64".into(),
            Self::StrLit => "str".into(),
            Self::StackPool => "pool".into(),
            Self::FnClosure => "fn".into(),
            Self::Slice(elem) => format!("slice_{}", elem.mangle()),
            Self::Struct { name, type_args } | Self::Enum { name, type_args } => {
                if type_args.is_empty() {
                    name.clone()
                } else {
                    let args: Vec<String> = type_args.iter().map(Self::mangle).collect();
                    format!("{name}_{}", args.join("_"))
                }
            }
            Self::Tuple(es) => {
                let args: Vec<String> = es.iter().map(Self::mangle).collect();
                format!("tup_{}", args.join("_"))
            }
        }
    }

    pub fn scalar_mir_type(&self) -> MirType {
        match self {
            Self::Unit | Self::StrLit | Self::FnClosure => MirType::Unit,
            Self::Int(_) => MirType::I64,
            Self::F64 => MirType::F64,
            Self::StackPool => MirType::PoolPtr,
            Self::Slice(_) | Self::Struct { .. } | Self::Enum { .. } | Self::Tuple(_) => {
                MirType::PtrI64
            }
        }
    }
}

#[derive(Debug, Clone)]
struct FnTemplate {
    qname: String,
    decl: FnDecl,
    proven: bool,
    receiver_struct: Option<String>,
}

#[derive(Debug, Clone)]
struct MonoInstanceKey {
    fn_name: String,
    type_args: Vec<ResolvedTy>,
    closure_bindings: BTreeMap<String, (Vec<String>, Expr)>,
    closure_tag: Option<usize>,
}

impl MonoInstanceKey {
    fn export_name(&self) -> String {
        let mut base = if self.type_args.is_empty() {
            format!("trout_{}", self.fn_name)
        } else {
            let suffix: Vec<String> = self.type_args.iter().map(ResolvedTy::mangle).collect();
            format!("trout_{}__{}", self.fn_name, suffix.join("__"))
        };
        if let Some(tag) = self.closure_tag {
            base.push_str(&format!("__cl{tag}"));
        }
        base
    }
}

struct WorkspaceIndex {
    structs: BTreeMap<String, StructDecl>,
    enums: BTreeMap<String, EnumDecl>,
    consts: BTreeMap<String, (TypeExpr, Expr)>,
    fns: BTreeMap<String, FnTemplate>,
    methods: BTreeMap<(String, String), String>,
    variant_to_enum: BTreeMap<String, String>,
    mono_queue: VecDeque<MonoInstanceKey>,
    mono_seen: BTreeSet<String>,
    next_closure_tag: usize,
}

impl WorkspaceIndex {
    fn new(
        files: &[SourceFile],
        proven_symbols: &BTreeMap<String, bool>,
        specialized_exports: &BTreeSet<String>,
    ) -> Self {
        let mut idx = Self {
            structs: BTreeMap::new(),
            enums: BTreeMap::new(),
            consts: BTreeMap::new(),
            fns: BTreeMap::new(),
            methods: BTreeMap::new(),
            variant_to_enum: BTreeMap::new(),
            mono_queue: VecDeque::new(),
            mono_seen: BTreeSet::new(),
            next_closure_tag: 0,
        };

        // Pass 1: collect structs, enums, and consts first so `impl Struct` detects struct names.
        for f in files {
            for item in &f.items {
                match &item.kind {
                    TopItemKind::Struct(s) => {
                        idx.structs.insert(s.name.clone(), s.clone());
                    }
                    TopItemKind::Enum(e) => {
                        for v in &e.variants {
                            idx.variant_to_enum.insert(v.name.clone(), e.name.clone());
                        }
                        idx.enums.insert(e.name.clone(), e.clone());
                    }
                    TopItemKind::Const(c) => {
                        idx.consts
                            .insert(c.name.clone(), (c.ty.clone(), c.value.clone()));
                    }
                    TopItemKind::Spec(sp) => {
                        for m in &sp.members {
                            match &m.kind {
                                SpecMemberKind::Struct(s) => {
                                    idx.structs.insert(s.name.clone(), s.clone());
                                }
                                SpecMemberKind::Enum(e) => {
                                    for v in &e.variants {
                                        idx.variant_to_enum.insert(v.name.clone(), e.name.clone());
                                    }
                                    idx.enums.insert(e.name.clone(), e.clone());
                                }
                                SpecMemberKind::Const(c) => {
                                    idx.consts
                                        .insert(c.name.clone(), (c.ty.clone(), c.value.clone()));
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        // Pass 2: collect functions and `impl` methods
        for f in files {
            for item in &f.items {
                if item
                    .attrs
                    .iter()
                    .any(|a| a.name == "sim_test" || a.name == "test")
                {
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
                                    receiver_struct: None,
                                },
                            );
                        }
                    }
                    TopItemKind::Impl(imp) => {
                        let prefix = imp.path.display_str();
                        let target_struct = imp
                            .for_type
                            .as_ref()
                            .and_then(|t| match &t.kind {
                                TypeKind::Named { path, .. } => Some(path.last_ident().to_string()),
                                _ => None,
                            })
                            .or_else(|| {
                                let last = imp.path.last_ident().to_string();
                                idx.structs.contains_key(&last).then_some(last)
                            });
                        for m in &imp.members {
                            if let ImplMemberKind::Fn(decl) = &m.kind {
                                let has_recv = decl
                                    .sig
                                    .params
                                    .first()
                                    .is_some_and(|p| matches!(p, Param::Receiver { .. }));
                                let fn_key = if let Some(ref sname) = target_struct
                                    && has_recv
                                {
                                    format!("{sname}__{}", decl.sig.name)
                                } else {
                                    decl.sig.name.clone()
                                };
                                let export = format!("trout_{fn_key}");
                                if !specialized_exports.contains(&export)
                                    && is_general_lowerable(decl)
                                {
                                    let qname = format!("{prefix}::{}", decl.sig.name);
                                    let proven = *proven_symbols
                                        .get(&qname)
                                        .or_else(|| proven_symbols.get(&decl.sig.name))
                                        .unwrap_or(&false);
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
                                    idx.fns.insert(
                                        fn_key,
                                        FnTemplate {
                                            qname,
                                            decl: decl.clone(),
                                            proven,
                                            receiver_struct: recv,
                                        },
                                    );
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        // Seed monomorphization queue with all non-generic, non-higher-order general functions.
        let roots: Vec<String> = idx
            .fns
            .iter()
            .filter(|(_, t)| {
                t.decl.sig.generics.iter().all(|g| g.is_effect)
                    && !fn_takes_closure_param(&t.decl)
                    && t.receiver_struct.is_none()
            })
            .map(|(k, _)| k.clone())
            .collect();
        for name in roots {
            idx.enqueue_mono(name, Vec::new(), BTreeMap::new(), None);
        }

        idx
    }

    fn enqueue_mono(
        &mut self,
        fn_name: String,
        type_args: Vec<ResolvedTy>,
        closure_bindings: BTreeMap<String, (Vec<String>, Expr)>,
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
                let last = path.last_ident();
                if let Some(sub) = subst.get(last) {
                    return Ok(sub.clone());
                }
                match last {
                    "unit" => Ok(ResolvedTy::Unit),
                    "bool" => Ok(ResolvedTy::Int(IntKind::Bool)),
                    "i8" => Ok(ResolvedTy::Int(IntKind::I8)),
                    "i16" => Ok(ResolvedTy::Int(IntKind::I16)),
                    "i32" => Ok(ResolvedTy::Int(IntKind::I32)),
                    "i64" | "int" => Ok(ResolvedTy::Int(IntKind::I64)),
                    "isize" => Ok(ResolvedTy::Int(IntKind::Isize)),
                    "u8" => Ok(ResolvedTy::Int(IntKind::U8)),
                    "u16" => Ok(ResolvedTy::Int(IntKind::U16)),
                    "u32" => Ok(ResolvedTy::Int(IntKind::U32)),
                    "u64" => Ok(ResolvedTy::Int(IntKind::U64)),
                    "usize" => Ok(ResolvedTy::Int(IntKind::Usize)),
                    "f64" | "f32" | "real" => Ok(ResolvedTy::F64),
                    "PoolFull" => Ok(ResolvedTy::Enum {
                        name: "PoolFull".into(),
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
                    other => Err(err(format!("unsupported type `{other}` in general MIR"))),
                }
            }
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
            ResolvedTy::Int(_) | ResolvedTy::F64 | ResolvedTy::StackPool => Ok(1),
            ResolvedTy::Slice(_) => Ok(2),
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
    if decl.sig.effects.iter().any(|e| e.name == "Async") {
        return false;
    }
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
    let dbg = format!("{:?}", decl.body);
    !(dbg.contains("TaskPool")
        || dbg.contains("SlotPool")
        || dbg.contains("SlicePool")
        || dbg.contains("ArenaPool")
        || dbg.contains("AsyncScope"))
}

fn type_uses_unlowerable_runtime_type(te: &TypeExpr) -> bool {
    match &te.kind {
        TypeKind::Named { path, args, .. } => {
            if matches!(
                path.last_ident(),
                "TaskPool"
                    | "SlotPool"
                    | "SlicePool"
                    | "ArenaPool"
                    | "Str"
                    | "String"
                    | "Box"
                    | "TaskGraph"
                    | "Context"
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
        TypeKind::Array { .. } | TypeKind::Dyn(_) => true,
    }
}

pub fn lower_general_functions(
    files: &[SourceFile],
    proven_symbols: &BTreeMap<String, bool>,
    specialized_exports: &BTreeSet<String>,
) -> Result<Vec<MirFn>, LowerError> {
    let mut index = WorkspaceIndex::new(files, proven_symbols, specialized_exports);
    let mut out = Vec::new();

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
        let mfn = lower_single_fn(
            &tmpl,
            &key.export_name(),
            &subst,
            &key.closure_bindings,
            &mut index,
        )?;
        out.push(mfn);
    }

    Ok(out)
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

#[derive(Debug, Clone)]
struct VarBinding {
    mir_name: String,
    ty: ResolvedTy,
    is_ptr_to_scalar: bool, // true if scalar param passed by `mut` pointer
}

struct FnLowerer<'a> {
    index: &'a mut WorkspaceIndex,
    subst: &'a BTreeMap<String, ResolvedTy>,
    ret_ty: ResolvedTy,
    ret_out_ptr: Option<String>,
    locals: BTreeMap<String, MirType>,
    vars: BTreeMap<String, VarBinding>,
    closures: BTreeMap<String, (Vec<String>, Expr)>,
    blocks: Vec<MirBlock>,
    cur_label: String,
    cur_stmts: Vec<MirStmt>,
    terminated: bool,
    tmp_id: usize,
    bb_id: usize,
    loop_stack: Vec<(String, String)>, // (continue_bb, break_bb)
}

impl<'a> FnLowerer<'a> {
    fn fresh_local(&mut self, prefix: &str, ty: MirType) -> String {
        let name = format!("{prefix}_{}", self.tmp_id);
        self.tmp_id += 1;
        self.locals.insert(name.clone(), ty);
        name
    }

    fn fresh_bb(&mut self, prefix: &str) -> String {
        let name = format!("{prefix}_{}", self.bb_id);
        self.bb_id += 1;
        name
    }

    fn emit(&mut self, stmt: MirStmt) {
        if !self.terminated {
            self.cur_stmts.push(stmt);
        }
    }

    fn terminate(&mut self, term: MirTerminator) {
        if !self.terminated {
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
        match val {
            LoweredVal::Unit | LoweredVal::StrConst(_) => Ok(()),
            LoweredVal::Scalar { op, ty } => {
                if ty.is_f64() {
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
                if matches!(ty, ResolvedTy::Slice(_)) {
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
                if matches!(ty, ResolvedTy::Slice(_)) {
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

    fn emit_return_val(&mut self, val: LoweredVal) -> Result<(), LowerError> {
        if self.ret_ty == ResolvedTy::Unit {
            self.terminate(MirTerminator::Return);
            return Ok(());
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
        for st in &blk.stmts {
            if self.terminated {
                break;
            }
            self.lower_stmt(st)?;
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
        Ok(res)
    }

    fn lower_stmt(&mut self, st: &Stmt) -> Result<(), LowerError> {
        match &st.kind {
            StmtKind::Let {
                pattern, ty, value, ..
            } => {
                // Zero-allocation inline closure binding: `let f = |x| expr`
                if let ExprKind::Closure { params, body } = &value.kind
                    && let Pattern::Ident(name, _) | Pattern::MutIdent(name, _) = pattern
                {
                    self.closures
                        .insert(name.clone(), (params.clone(), (**body).clone()));
                    return Ok(());
                }
                let annot = match ty {
                    Some(t) => Some(self.index.resolve_type(t, self.subst)?),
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
                let cap_bytes = self.extract_pool_capacity(value).unwrap_or(4096);
                let buf_words = (cap_bytes / 8).max(16) + 8;
                let pool_dst = self.fresh_local(&format!("pool_{name}"), MirType::PoolPtr);
                self.emit(MirStmt::PoolInit {
                    pool_dst: pool_dst.clone(),
                    buf_words,
                    cap_bytes,
                });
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
                let effective_ty = annot.cloned().unwrap_or_else(|| val.ty());
                if effective_ty == ResolvedTy::Unit {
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
                let binding = self
                    .vars
                    .get(name)
                    .cloned()
                    .ok_or_else(|| err(format!("assignment to unknown variable `{name}`")))?;
                let rhs = self.lower_expr(value, Some(&binding.ty))?;
                if binding.ty.is_aggregate() {
                    if op != AssignOp::Eq {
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
                let LoweredVal::AggregatePtr {
                    ptr_local,
                    ty: ResolvedTy::Slice(elem_ty),
                } = slice_val
                else {
                    return Err(err("indexed assignment target must be a `Slice[T]`"));
                };
                let iv = self.lower_expr(idx_expr, Some(&ResolvedTy::Int(IntKind::I64)))?;
                let LoweredVal::Scalar { op: idx_op, .. } = iv else {
                    return Err(err("slice index must be an integer"));
                };
                let data_ptr = self.fresh_local("sl_data", MirType::PtrI64);
                self.emit(MirStmt::LoadPtr {
                    dst: data_ptr.clone(),
                    base: ptr_local,
                    idx: MirOperand::ConstI64(0),
                });
                let rhs = self.lower_expr(value, Some(&elem_ty))?;
                let final_val = if op == AssignOp::Eq {
                    rhs
                } else {
                    let cur = if elem_ty.is_f64() {
                        let tmp = self.fresh_local("sl_cur", MirType::F64);
                        self.emit(MirStmt::LoadF64 {
                            dst: tmp.clone(),
                            base: data_ptr.clone(),
                            idx: idx_op.clone(),
                            bounds_proven: false,
                        });
                        LoweredVal::Scalar {
                            op: MirOperand::Local(tmp),
                            ty: (*elem_ty).clone(),
                        }
                    } else {
                        let tmp = self.fresh_local("sl_cur", MirType::I64);
                        self.emit(MirStmt::LoadI64 {
                            dst: tmp.clone(),
                            base: data_ptr.clone(),
                            idx: idx_op.clone(),
                            bounds_proven: false,
                        });
                        LoweredVal::Scalar {
                            op: MirOperand::Local(tmp),
                            ty: (*elem_ty).clone(),
                        }
                    };
                    self.lower_arith_op(assign_to_binop(op), cur, rhs)?
                };
                let LoweredVal::Scalar { op: val_op, .. } = final_val else {
                    return Err(err("slice element assignment requires scalar element"));
                };
                if elem_ty.is_f64() {
                    self.emit(MirStmt::StoreF64 {
                        base: data_ptr,
                        idx: idx_op,
                        val: val_op,
                        bounds_proven: false,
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
                Err(err(format!("struct `{name}` has no field `{field_name}`")))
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
            _ => Err(err(format!("type has no field `{field_name}`"))),
        }
    }

    fn read_var(&mut self, b: &VarBinding) -> LoweredVal {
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

    fn lower_expr(
        &mut self,
        expr: &Expr,
        expected: Option<&ResolvedTy>,
    ) -> Result<LoweredVal, LowerError> {
        match &expr.kind {
            ExprKind::IntLit(raw) => {
                let cleaned = raw.replace('_', "");
                let val = cleaned
                    .parse::<i64>()
                    .map_err(|_| err(format!("invalid integer literal `{raw}`")))?;
                let ty = match expected {
                    Some(ResolvedTy::Int(k)) => ResolvedTy::Int(*k),
                    _ => ResolvedTy::Int(IntKind::I64),
                };
                Ok(LoweredVal::Scalar {
                    op: MirOperand::ConstI64(val),
                    ty,
                })
            }
            ExprKind::FloatLit(raw) => {
                let cleaned = raw.replace('_', "");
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
            ExprKind::StringLit(s) => Ok(LoweredVal::StrConst(s.clone())),
            ExprKind::Grouped(inner) => self.lower_expr(inner, expected),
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
                if name == "None" {
                    return self.construct_variant("Option", "None", &[], expected);
                }
                if name == "PoolFull" {
                    return self.construct_variant("PoolFull", "PoolFull", &[], expected);
                }
                if let Some(ename) = self.index.variant_to_enum.get(name).cloned() {
                    return self.construct_variant(&ename, name, &[], expected);
                }
                if let Some((cty, cexpr)) = self.index.consts.get(name).cloned() {
                    let rty = self.index.resolve_type(&cty, self.subst)?;
                    return self.lower_expr(&cexpr, Some(&rty));
                }
                Err(err(format!("unknown identifier `{name}`")))
            }
            ExprKind::Path(path) => {
                let disp = path.display_str();
                if disp == "i64::MAX" {
                    return Ok(LoweredVal::Scalar {
                        op: MirOperand::ConstI64(i64::MAX),
                        ty: ResolvedTy::Int(IntKind::I64),
                    });
                }
                if disp == "i64::MIN" {
                    return Ok(LoweredVal::Scalar {
                        op: MirOperand::ConstI64(i64::MIN),
                        ty: ResolvedTy::Int(IntKind::I64),
                    });
                }
                if disp == "u8::MAX" {
                    return Ok(LoweredVal::Scalar {
                        op: MirOperand::ConstI64(255),
                        ty: ResolvedTy::Int(IntKind::U8),
                    });
                }
                if path.segments.len() >= 2 {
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
                    let ev = self.lower_expr(e, expected_elems.and_then(|ts| ts.get(i)))?;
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
                    let ev = self.lower_expr(e, expected_elem)?;
                    if i == 0 && expected_elem.is_none() {
                        elem_ty = ev.ty();
                    }
                    lowered.push(ev);
                }
                let data_ptr = self.fresh_local("arr_data", MirType::PtrI64);
                self.emit(MirStmt::StackAllocWords {
                    dst: data_ptr.clone(),
                    words: (elems.len() as u64).max(1),
                });
                for (i, ev) in lowered.iter().enumerate() {
                    let LoweredVal::Scalar { op, .. } = ev else {
                        return Err(err("array literal elements must be scalars"));
                    };
                    if elem_ty.is_f64() {
                        self.emit(MirStmt::StoreF64 {
                            base: data_ptr.clone(),
                            idx: MirOperand::ConstI64(i as i64),
                            val: op.clone(),
                            bounds_proven: true,
                        });
                    } else {
                        self.emit(MirStmt::StoreI64 {
                            base: data_ptr.clone(),
                            idx: MirOperand::ConstI64(i as i64),
                            val: op.clone(),
                            bounds_proven: true,
                        });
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
                let LoweredVal::AggregatePtr {
                    ptr_local,
                    ty: ResolvedTy::Slice(elem_ty),
                } = base
                else {
                    return Err(err("indexing requires a `Slice[T]` value"));
                };
                let iv = self.lower_expr(idx_expr, Some(&ResolvedTy::Int(IntKind::I64)))?;
                let LoweredVal::Scalar { op: idx_op, .. } = iv else {
                    return Err(err("slice index must be an integer"));
                };
                let data_ptr = self.fresh_local("sl_ptr", MirType::PtrI64);
                self.emit(MirStmt::LoadPtr {
                    dst: data_ptr.clone(),
                    base: ptr_local,
                    idx: MirOperand::ConstI64(0),
                });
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
                        ty: (*elem_ty).clone(),
                    })
                } else {
                    let dst = self.fresh_local("sl_v", MirType::I64);
                    self.emit(MirStmt::LoadI64 {
                        dst: dst.clone(),
                        base: data_ptr,
                        idx: idx_op,
                        bounds_proven: false,
                    });
                    Ok(LoweredVal::Scalar {
                        op: MirOperand::Local(dst),
                        ty: (*elem_ty).clone(),
                    })
                }
            }
            ExprKind::StructLit { path, fields } => {
                let sname = path.last_ident().to_string();
                let decl = self
                    .index
                    .structs
                    .get(&sname)
                    .cloned()
                    .ok_or_else(|| err(format!("unknown struct `{sname}`")))?;

                // Infer generic struct type arguments from expected type or field values
                let type_args = match expected {
                    Some(ResolvedTy::Struct {
                        name, type_args, ..
                    }) if name == &sname => type_args.clone(),
                    _ => {
                        let gparams: Vec<String> = decl
                            .generics
                            .iter()
                            .filter(|g| !g.is_effect)
                            .map(|g| g.name.clone())
                            .collect();
                        if gparams.is_empty() {
                            Vec::new()
                        } else {
                            let mut inferred: BTreeMap<String, ResolvedTy> = BTreeMap::new();
                            for fdecl in &decl.fields {
                                if let TypeKind::Named { path: fp, .. } = &fdecl.ty.kind
                                    && gparams.contains(&fp.last_ident().to_string())
                                    && let Some(litf) =
                                        fields.iter().find(|lf| lf.name == fdecl.name)
                                {
                                    let fv = self.lower_expr(&litf.value, None)?;
                                    inferred.insert(fp.last_ident().to_string(), fv.ty());
                                }
                            }
                            gparams
                                .iter()
                                .map(|g| {
                                    inferred
                                        .get(g)
                                        .cloned()
                                        .unwrap_or(ResolvedTy::Int(IntKind::I64))
                                })
                                .collect()
                        }
                    }
                };

                let layout = self.index.struct_fields(&sname, &type_args)?;
                let sty = ResolvedTy::Struct {
                    name: sname.clone(),
                    type_args,
                };
                let ptr = self.alloc_aggregate(&format!("st_{sname}"), &sty)?;
                for (fname, fty, off) in layout {
                    let litf = fields
                        .iter()
                        .find(|f| f.name == fname)
                        .ok_or_else(|| err(format!("missing field `{fname}` in `{sname}`")))?;
                    let fv = self.lower_expr(&litf.value, Some(&fty))?;
                    self.store_val_into_words(&fv, &ptr, off)?;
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
                if name == "len" && matches!(ty, ResolvedTy::Slice(_)) {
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
                let v = self.lower_expr(inner, expected)?;
                let LoweredVal::Scalar { op: mop, ty } = v else {
                    return Err(err("unary operator requires scalar operand"));
                };
                match op {
                    UnaryOp::Neg => {
                        if ty.is_f64() {
                            let dst = self.fresh_local("fneg", MirType::F64);
                            self.emit(MirStmt::FBinOp {
                                dst: dst.clone(),
                                op: MirBinOp::Sub,
                                lhs: MirOperand::f64_const(0.0),
                                rhs: mop,
                            });
                            Ok(LoweredVal::Scalar {
                                op: MirOperand::Local(dst),
                                ty: ResolvedTy::F64,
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
                }
            }
            ExprKind::Binary { op, lhs, rhs } => self.lower_binary(*op, lhs, rhs, expected),
            ExprKind::Cast { expr: inner, ty } => {
                let dst_ty = self.index.resolve_type(ty, self.subst)?;
                let v = self.lower_expr(inner, None)?;
                let LoweredVal::Scalar {
                    op: mop,
                    ty: src_ty,
                } = v
                else {
                    return Err(err("cast requires scalar operand"));
                };
                if src_ty.is_f64() && !dst_ty.is_f64() {
                    let dst = self.fresh_local("f2i_cast", MirType::I64);
                    self.emit(MirStmt::F64ToInt {
                        dst: dst.clone(),
                        val: mop,
                    });
                    Ok(LoweredVal::Scalar {
                        op: MirOperand::Local(dst),
                        ty: dst_ty,
                    })
                } else if !src_ty.is_f64() && dst_ty.is_f64() {
                    let dst = self.fresh_local("i2f_cast", MirType::F64);
                    self.emit(MirStmt::IntToF64 {
                        dst: dst.clone(),
                        val: mop,
                    });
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
                let (_, break_bb) = self
                    .loop_stack
                    .last()
                    .cloned()
                    .ok_or_else(|| err("`break` outside loop"))?;
                self.terminate(MirTerminator::Jump(break_bb));
                Ok(LoweredVal::Unit)
            }
            ExprKind::Continue => {
                let (cont_bb, _) = self
                    .loop_stack
                    .last()
                    .cloned()
                    .ok_or_else(|| err("`continue` outside loop"))?;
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
            ExprKind::Try(inner) => self.lower_try(inner),
            ExprKind::Call { callee, args } => self.lower_call(callee, args, expected),
            _ => Err(err(format!(
                "unsupported expression in general MIR lowerer: {:?}",
                expr.kind
            ))),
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

        let lv = self.lower_expr(lhs, expected)?;
        let rv = self.lower_expr(rhs, Some(&lv.ty()))?;

        // Comparisons
        if let Some(cmp) = binop_to_cmp(op) {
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
            } else {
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

    fn lower_arith_op(
        &mut self,
        op: BinOp,
        lv: LoweredVal,
        rv: LoweredVal,
    ) -> Result<LoweredVal, LowerError> {
        let (LoweredVal::Scalar { op: lop, ty: lty }, LoweredVal::Scalar { op: rop, .. }) =
            (lv, rv)
        else {
            return Err(err("arithmetic operator requires scalar operands"));
        };

        if lty.is_f64() {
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

        let kind = lty.int_kind().unwrap_or(IntKind::I64);
        match op {
            BinOp::Add
            | BinOp::Sub
            | BinOp::Mul
            | BinOp::Div
            | BinOp::Rem
            | BinOp::Shl
            | BinOp::Shr => {
                let mop = match op {
                    BinOp::Add => MirBinOp::Add,
                    BinOp::Sub => MirBinOp::Sub,
                    BinOp::Mul => MirBinOp::Mul,
                    BinOp::Div => MirBinOp::Div,
                    BinOp::Rem => MirBinOp::Rem,
                    BinOp::Shl => MirBinOp::Shl,
                    BinOp::Shr => MirBinOp::Shr,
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
            if !self.terminated {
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

        self.loop_stack.push((hdr_bb.clone(), exit_bb.clone()));
        self.start_block(body_bb);
        let _ = self.lower_block(body, None)?;
        if !self.terminated {
            self.terminate(MirTerminator::Jump(hdr_bb));
        }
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
        self.loop_stack.push((step_bb.clone(), exit_bb.clone()));
        self.start_block(body_bb);
        let _ = self.lower_block(body, None)?;
        if !self.terminated {
            self.terminate(MirTerminator::Jump(step_bb.clone()));
        }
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

                    // Enter body_bb and bind payload patterns (including nested variant patterns!)
                    self.start_block(body_bb.clone());
                    let mut off = 1u64;
                    let mut nested_mismatch = false;
                    for (subpat, fty) in args.iter().zip(field_tys.iter()) {
                        let fval = self.load_val_from_words(ptr_local, off, fty)?;
                        off += self.index.word_count(fty)?;
                        match subpat {
                            Pattern::Wildcard(_) => {}
                            Pattern::Ident(..) | Pattern::MutIdent(..) | Pattern::Tuple(..) => {
                                self.bind_pattern(subpat, fval, Some(fty))?;
                            }
                            Pattern::Variant {
                                path: spath,
                                args: sargs,
                                ..
                            } => {
                                // Support nested variant pattern like `Err(ReserveErr::Insufficient(a))`
                                if let LoweredVal::AggregatePtr {
                                    ptr_local: inner_ptr,
                                    ty:
                                        ResolvedTy::Enum {
                                            name: iname,
                                            type_args: itargs,
                                        },
                                } = fval
                                {
                                    let ivname = spath.last_ident();
                                    let ivars = self.index.enum_variants(&iname, &itargs)?;
                                    let (itag, _, iftys) = ivars
                                        .into_iter()
                                        .find(|(_, vn, _)| vn == ivname)
                                        .ok_or_else(|| {
                                            err(format!("enum `{iname}` has no variant `{ivname}`"))
                                        })?;
                                    let ltag = self.fresh_local("ntag", MirType::I64);
                                    self.emit(MirStmt::LoadI64 {
                                        dst: ltag.clone(),
                                        base: inner_ptr.clone(),
                                        idx: MirOperand::ConstI64(0),
                                        bounds_proven: true,
                                    });
                                    let ok_nested = self.fresh_bb("nested_ok");
                                    self.terminate(MirTerminator::BranchCmp {
                                        lhs: MirOperand::Local(ltag),
                                        cmp: MirCmp::Eq,
                                        rhs: MirOperand::ConstI64(itag),
                                        then_bb: ok_nested.clone(),
                                        else_bb: fail_bb.clone(),
                                    });
                                    self.start_block(ok_nested);
                                    let mut ioff = 1u64;
                                    for (np, nfty) in sargs.iter().zip(iftys.iter()) {
                                        let nfval =
                                            self.load_val_from_words(&inner_ptr, ioff, nfty)?;
                                        ioff += self.index.word_count(nfty)?;
                                        self.bind_pattern(np, nfval, Some(nfty))?;
                                    }
                                    nested_mismatch = true;
                                } else {
                                    return Err(err("nested variant pattern on non-enum"));
                                }
                            }
                            Pattern::IntLit(s, _) => {
                                let n = s.replace('_', "").parse::<i64>().unwrap_or(0);
                                if let LoweredVal::Scalar { op: fop, .. } = fval {
                                    let ok_n = self.fresh_bb("lit_ok");
                                    self.terminate(MirTerminator::BranchCmp {
                                        lhs: fop,
                                        cmp: MirCmp::Eq,
                                        rhs: MirOperand::ConstI64(n),
                                        then_bb: ok_n.clone(),
                                        else_bb: fail_bb.clone(),
                                    });
                                    self.start_block(ok_n);
                                    nested_mismatch = true;
                                }
                            }
                            Pattern::BoolLit(b, _) => {
                                if let LoweredVal::Scalar { op: fop, .. } = fval {
                                    let ok_b = self.fresh_bb("bool_ok");
                                    self.terminate(MirTerminator::BranchCmp {
                                        lhs: fop,
                                        cmp: MirCmp::Eq,
                                        rhs: MirOperand::ConstI64(if *b { 1 } else { 0 }),
                                        then_bb: ok_b.clone(),
                                        else_bb: fail_bb.clone(),
                                    });
                                    self.start_block(ok_b);
                                    nested_mismatch = true;
                                }
                            }
                        }
                    }
                    let _ = nested_mismatch;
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

        // Fallthrough unreachable block (if exhaustive match fell through, jump to join)
        self.start_block(next_test_bb);
        if any_reaches_join {
            self.terminate(MirTerminator::Jump(join_bb.clone()));
            self.start_block(join_bb);
        } else {
            return Ok(LoweredVal::Unit);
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
        for (a, fty) in args.iter().zip(field_tys.iter()) {
            let av = self.lower_expr(&a.expr, Some(fty))?;
            self.store_val_into_words(&av, &ptr, off)?;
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
        // 0. Zero-allocation inline closure invocation (`let f = |x| ...; f(a)`)
        if let ExprKind::Ident(fname) = &callee.kind
            && let Some((cparams, cbody)) = self.closures.get(fname).cloned()
        {
            if cparams.len() != args.len() {
                return Err(err(format!(
                    "closure `{fname}` expected {} args, got {}",
                    cparams.len(),
                    args.len()
                )));
            }
            let mut arg_vals = Vec::with_capacity(args.len());
            for a in args {
                arg_vals.push(self.lower_expr(&a.expr, None)?);
            }
            let saved_vars = self.vars.clone();
            for (pname, aval) in cparams.iter().zip(arg_vals) {
                self.bind_pattern(&Pattern::Ident(pname.clone(), callee.span), aval, None)?;
            }
            let res = self.lower_expr(&cbody, expected)?;
            self.vars = saved_vars;
            return Ok(res);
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

        // 0c. Method calls on pools (`p.remaining()`, `p.alloc_slice[T]`, `p.try_alloc_slice[T]`),
        //     slices (`xs.freeze()`), and `impl` structs (`recv.method(...)`)
        if let Some((recv_expr, method_name, method_type_args)) =
            self.extract_method_target(callee)?
        {
            // Pool methods
            if let ExprKind::Ident(pvar) = &recv_expr.kind
                && let Some(pb) = self.vars.get(pvar).cloned()
                && pb.ty == ResolvedTy::StackPool
            {
                match method_name.as_str() {
                    "remaining" => {
                        let dst = self.fresh_local("p_rem", MirType::I64);
                        self.emit(MirStmt::PoolRemaining {
                            dst: dst.clone(),
                            pool: pb.mir_name,
                        });
                        return Ok(LoweredVal::Scalar {
                            op: MirOperand::Local(dst),
                            ty: ResolvedTy::Int(IntKind::I64),
                        });
                    }
                    "alloc_slice" | "try_alloc_slice" => {
                        return self.lower_pool_alloc_slice(
                            &pb.mir_name,
                            method_name == "try_alloc_slice",
                            &method_type_args,
                            args,
                        );
                    }
                    _ => {}
                }
            }

            // Slice `.freeze()` (zero-cost MVS freeze)
            if method_name == "freeze" && args.is_empty() {
                return self.lower_expr(recv_expr, expected);
            }

            // User struct `impl` methods (`recv.method(args...)`)
            let recv_ty = self.peek_expr_struct_name(recv_expr);
            if let Some(sname) = recv_ty
                && let Some(fn_key) = self
                    .index
                    .methods
                    .get(&(sname.clone(), method_name.clone()))
                    .cloned()
            {
                return self.lower_method_call(recv_expr, &fn_key, args);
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
                LoweredVal::StrConst(text) => self.emit(MirStmt::PrintStr { text }),
                LoweredVal::Scalar { op, ty } if ty.is_f64() => {
                    self.emit(MirStmt::PrintF64 { val: op })
                }
                LoweredVal::Scalar { op, .. } => self.emit(MirStmt::PrintI64 { val: op }),
                _ => {
                    return Err(err(
                        "`println` supports string literals, ints, bools, and f64",
                    ));
                }
            }
            return Ok(LoweredVal::Unit);
        }

        // 2. Enum variant constructors (`Some`, `Ok`, `Err`, `Enum::Variant(...)`, bare `Variant(...)`)
        match &callee.kind {
            ExprKind::Ident(n) if n == "Some" => {
                return self.construct_variant("Option", "Some", args, expected);
            }
            ExprKind::Ident(n) if n == "Ok" => {
                return self.construct_variant("Result", "Ok", args, expected);
            }
            ExprKind::Ident(n) if n == "Err" => {
                return self.construct_variant("Result", "Err", args, expected);
            }
            ExprKind::Ident(n) if self.index.variant_to_enum.contains_key(n) => {
                let ename = self.index.variant_to_enum[n].clone();
                return self.construct_variant(&ename, n, args, expected);
            }
            ExprKind::Path(p) if p.segments.len() >= 2 => {
                let ename = &p.segments[p.segments.len() - 2].name;
                let vname = &p.segments[p.segments.len() - 1].name;
                if ename == "Option" || ename == "Result" || self.index.enums.contains_key(ename) {
                    return self.construct_variant(ename, vname, args, expected);
                }
            }
            _ => {}
        }

        // 3. Direct or generic function call (`foo(a, b)` or `foo[f64](a, b)`)
        let (fn_name, explicit_targs) = match &callee.kind {
            ExprKind::Ident(n) => (n.clone(), Vec::new()),
            ExprKind::Path(p) => (p.last_ident().to_string(), Vec::new()),
            ExprKind::Bracket { target, items } => {
                let base_name = match &target.kind {
                    ExprKind::Ident(n) => n.clone(),
                    ExprKind::Path(p) => p.last_ident().to_string(),
                    _ => return Err(err("unsupported generic callee target")),
                };
                let mut targs = Vec::new();
                for it in items {
                    match it {
                        BracketItem::Type(t) => targs.push(self.index.resolve_type(t, self.subst)?),
                        BracketItem::Expr(Expr {
                            kind: ExprKind::Ident(id),
                            ..
                        }) => {
                            let te = TypeExpr {
                                kind: TypeKind::Named {
                                    path: Path {
                                        segments: vec![PathSegment {
                                            name: id.clone(),
                                            sep: PathSep::None,
                                        }],
                                        span: callee.span,
                                    },
                                    args: vec![],
                                    member: None,
                                    region: None,
                                },
                                span: callee.span,
                            };
                            targs.push(self.index.resolve_type(&te, self.subst)?);
                        }
                        BracketItem::Effect(_) => {}
                        _ => return Err(err("unsupported generic bracket argument")),
                    }
                }
                (base_name, targs)
            }
            _ => return Err(err("unsupported indirect call expression")),
        };

        let tmpl = self
            .index
            .fns
            .get(&fn_name)
            .cloned()
            .ok_or_else(|| err(format!("unknown callee `{fn_name}`")))?;

        let type_params: Vec<String> = tmpl
            .decl
            .sig
            .generics
            .iter()
            .filter(|g| !g.is_effect)
            .map(|g| g.name.clone())
            .collect();

        // Determine concrete type arguments (explicit or inferred from call arguments)
        let mut call_subst: BTreeMap<String, ResolvedTy> = BTreeMap::new();
        let mut lowered_args_cache: Vec<Option<LoweredVal>> = vec![None; args.len()];

        let type_args = if type_params.is_empty() {
            Vec::new()
        } else if explicit_targs.len() == type_params.len() {
            for (gp, ta) in type_params.iter().zip(explicit_targs.iter()) {
                call_subst.insert(gp.clone(), ta.clone());
            }
            explicit_targs
        } else {
            // Infer from argument expressions
            for (i, (p, a)) in tmpl.decl.sig.params.iter().zip(args.iter()).enumerate() {
                if let Param::Named {
                    ty: ParamType::Type(te),
                    ..
                } = p
                    && let TypeKind::Named { path, .. } = &te.kind
                    && type_params.contains(&path.last_ident().to_string())
                {
                    let av = self.lower_expr(&a.expr, None)?;
                    call_subst
                        .entry(path.last_ident().to_string())
                        .or_insert_with(|| av.ty());
                    lowered_args_cache[i] = Some(av);
                }
            }
            type_params
                .iter()
                .map(|g| {
                    call_subst
                        .get(g)
                        .cloned()
                        .unwrap_or(ResolvedTy::Int(IntKind::I64))
                })
                .collect()
        };

        let mut closure_bindings: BTreeMap<String, (Vec<String>, Expr)> = BTreeMap::new();
        for (p, a) in tmpl.decl.sig.params.iter().zip(args.iter()) {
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
                    ExprKind::Closure { params, body } => {
                        closure_bindings.insert(name.clone(), (params.clone(), (**body).clone()));
                    }
                    ExprKind::Ident(cname) if self.closures.contains_key(cname) => {
                        closure_bindings.insert(name.clone(), self.closures[cname].clone());
                    }
                    _ => {
                        return Err(err(format!(
                            "function parameter `{name}` expects an inline closure `|...| ...`"
                        )));
                    }
                }
            }
        }
        let closure_tag = if closure_bindings.is_empty() {
            None
        } else {
            let tag = self.index.next_closure_tag;
            self.index.next_closure_tag += 1;
            Some(tag)
        };

        let callee_export =
            self.index
                .enqueue_mono(fn_name.clone(), type_args, closure_bindings, closure_tag);

        let mut mir_args: Vec<(MirOperand, MirType)> = Vec::new();
        let mut mut_scalar_writebacks: Vec<(VarBinding, String)> = Vec::new();
        for (i, (p, a)) in tmpl.decl.sig.params.iter().zip(args.iter()).enumerate() {
            let Param::Named { mode, ty, .. } = p else {
                return Err(err("method receiver not supported in free call"));
            };
            match ty {
                ParamType::StackPool => {
                    if let ExprKind::Ident(pvar) = &a.expr.kind
                        && let Some(pb) = self.vars.get(pvar).cloned()
                        && pb.ty == ResolvedTy::StackPool
                    {
                        mir_args.push((MirOperand::Local(pb.mir_name), MirType::PoolPtr));
                        continue;
                    }
                    return Err(err("`@stack` argument must be a stack pool variable"));
                }
                ParamType::Type(te) => {
                    let pty = self.index.resolve_type(te, &call_subst)?;
                    if pty == ResolvedTy::FnClosure {
                        continue; // monomorphized inline into callee
                    }
                    if *mode == ParamMode::Mut {
                        if let ExprKind::Ident(vname) = &a.expr.kind {
                            let b = self
                                .vars
                                .get(vname)
                                .cloned()
                                .ok_or_else(|| err(format!("unknown mut arg `{vname}`")))?;
                            if pty.is_aggregate() || b.is_ptr_to_scalar {
                                mir_args.push((MirOperand::Local(b.mir_name), MirType::PtrI64));
                            } else {
                                let slot = self.fresh_local("mut_s", MirType::PtrI64);
                                self.emit(MirStmt::StackAllocWords {
                                    dst: slot.clone(),
                                    words: 1,
                                });
                                let cur = self.read_var(&b);
                                self.store_val_into_words(&cur, &slot, 0)?;
                                mir_args.push((MirOperand::Local(slot.clone()), MirType::PtrI64));
                                mut_scalar_writebacks.push((b, slot));
                            }
                        } else {
                            return Err(err("`mut` argument must be a variable identifier"));
                        }
                    } else {
                        let av = if let Some(cached) = lowered_args_cache[i].take() {
                            cached
                        } else {
                            self.lower_expr(&a.expr, Some(&pty))?
                        };
                        if pty.is_aggregate() {
                            // MVS value semantics: pass fresh stack copy for `in` aggregate!
                            let copy_ptr = self.alloc_aggregate("arg_cp", &pty)?;
                            self.store_val_into_words(&av, &copy_ptr, 0)?;
                            mir_args.push((MirOperand::Local(copy_ptr), MirType::PtrI64));
                        } else if let LoweredVal::Scalar { op, .. } = av {
                            mir_args.push((op, pty.scalar_mir_type()));
                        } else {
                            return Err(err("expected scalar argument"));
                        }
                    }
                }
            }
        }

        let callee_ret_ty = match &tmpl.decl.sig.ret_type {
            Some(rt) => self.index.resolve_type(rt, &call_subst)?,
            None => ResolvedTy::Unit,
        };

        let result_val = if callee_ret_ty.is_aggregate() {
            let out_ptr = self.alloc_aggregate("call_ret", &callee_ret_ty)?;
            mir_args.push((MirOperand::Local(out_ptr.clone()), MirType::PtrI64));
            self.emit(MirStmt::Call {
                dst: None,
                callee: callee_export,
                args: mir_args,
            });
            LoweredVal::AggregatePtr {
                ptr_local: out_ptr,
                ty: callee_ret_ty,
            }
        } else if callee_ret_ty == ResolvedTy::Unit {
            self.emit(MirStmt::Call {
                dst: None,
                callee: callee_export,
                args: mir_args,
            });
            LoweredVal::Unit
        } else {
            let mty = callee_ret_ty.scalar_mir_type();
            let dst = self.fresh_local("call_v", mty);
            self.emit(MirStmt::Call {
                dst: Some(dst.clone()),
                callee: callee_export,
                args: mir_args,
            });
            LoweredVal::Scalar {
                op: MirOperand::Local(dst),
                ty: callee_ret_ty,
            }
        };

        for (binding, slot) in mut_scalar_writebacks {
            let updated = self.load_val_from_words(&slot, 0, &binding.ty)?;
            if let LoweredVal::Scalar { op, .. } = updated {
                self.emit(MirStmt::Assign {
                    dst: binding.mir_name,
                    val: op,
                });
            }
        }

        Ok(result_val)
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
                    let mut targs = Vec::new();
                    for it in items {
                        if let BracketItem::Type(t) = it {
                            targs.push(self.index.resolve_type(t, self.subst)?);
                        }
                    }
                    return Ok(Some((recv, name.clone(), targs)));
                }
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    fn peek_expr_struct_name(&self, expr: &Expr) -> Option<String> {
        match &expr.kind {
            ExprKind::SelfRef => match self.vars.get("self").map(|b| &b.ty) {
                Some(ResolvedTy::Struct { name, .. }) => Some(name.clone()),
                _ => None,
            },
            ExprKind::Ident(n) => match self.vars.get(n).map(|b| &b.ty) {
                Some(ResolvedTy::Struct { name, .. }) => Some(name.clone()),
                _ => None,
            },
            ExprKind::StructLit { path, .. } => Some(path.last_ident().to_string()),
            ExprKind::Field { target, name } => {
                let parent = self.peek_expr_struct_name(target)?;
                let fields = self.index.struct_fields(&parent, &[]).ok()?;
                for (fname, fty, _) in fields {
                    if fname == *name
                        && let ResolvedTy::Struct { name: sn, .. } = fty
                    {
                        return Some(sn);
                    }
                }
                None
            }
            _ => None,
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
        let LoweredVal::Scalar { op: init_op, .. } = init_val else {
            return Err(err("slice allocation init value must be scalar"));
        };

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
        } else {
            self.emit(MirStmt::PoolAllocI64 {
                pool: pool_mir.to_string(),
                len: MirOperand::Local(len_loc.clone()),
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
        if elem_ty.is_f64() {
            self.emit(MirStmt::StoreF64 {
                base: ptr_loc.clone(),
                idx: MirOperand::Local(idx_loc.clone()),
                val: init_op,
                bounds_proven: true,
            });
        } else {
            self.emit(MirStmt::StoreI64 {
                base: ptr_loc.clone(),
                idx: MirOperand::Local(idx_loc.clone()),
                val: init_op,
                bounds_proven: true,
            });
        }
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
            let res_ty = ResolvedTy::Enum {
                name: "Result".into(),
                type_args: vec![
                    sl_ty,
                    ResolvedTy::Enum {
                        name: "PoolFull".into(),
                        type_args: vec![],
                    },
                ],
            };
            let res_ptr = self.alloc_aggregate("try_al_res", &res_ty)?;
            self.emit(MirStmt::StoreI64 {
                base: res_ptr.clone(),
                idx: MirOperand::ConstI64(0),
                val: MirOperand::Local(ok_loc),
                bounds_proven: true,
            });
            self.emit(MirStmt::StorePtr {
                base: res_ptr.clone(),
                idx: MirOperand::ConstI64(1),
                val: MirOperand::Local(ptr_loc),
            });
            self.emit(MirStmt::StoreI64 {
                base: res_ptr.clone(),
                idx: MirOperand::ConstI64(2),
                val: MirOperand::Local(len_loc),
                bounds_proven: true,
            });
            Ok(LoweredVal::AggregatePtr {
                ptr_local: res_ptr,
                ty: res_ty,
            })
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

    fn lower_method_call(
        &mut self,
        recv_expr: &Expr,
        fn_key: &str,
        args: &[CallArg],
    ) -> Result<LoweredVal, LowerError> {
        let tmpl = self
            .index
            .fns
            .get(fn_key)
            .cloned()
            .ok_or_else(|| err(format!("unknown method `{fn_key}`")))?;
        let is_mut_self = matches!(
            tmpl.decl.sig.params.first(),
            Some(Param::Receiver {
                mode: ParamMode::Mut,
                ..
            })
        );

        let callee_export =
            self.index
                .enqueue_mono(fn_key.to_string(), Vec::new(), BTreeMap::new(), None);
        let mut mir_args: Vec<(MirOperand, MirType)> = Vec::new();

        if is_mut_self {
            let (base_ptr, offset, _) = self.resolve_field_lvalue(recv_expr)?;
            if offset != 0 {
                return Err(err("nested struct field `mut self` call unsupported"));
            }
            mir_args.push((MirOperand::Local(base_ptr), MirType::PtrI64));
        } else {
            let rv = self.lower_expr(recv_expr, None)?;
            let rty = rv.ty();
            let copy_ptr = self.alloc_aggregate("self_cp", &rty)?;
            self.store_val_into_words(&rv, &copy_ptr, 0)?;
            mir_args.push((MirOperand::Local(copy_ptr), MirType::PtrI64));
        }

        let empty_subst = BTreeMap::new();
        for (p, a) in tmpl.decl.sig.params.iter().skip(1).zip(args.iter()) {
            let Param::Named { mode, ty, .. } = p else {
                continue;
            };
            match ty {
                ParamType::StackPool => {
                    if let ExprKind::Ident(pvar) = &a.expr.kind
                        && let Some(pb) = self.vars.get(pvar).cloned()
                    {
                        mir_args.push((MirOperand::Local(pb.mir_name), MirType::PoolPtr));
                    } else {
                        return Err(err("expected stack pool arg in method call"));
                    }
                }
                ParamType::Type(te) => {
                    let pty = self.index.resolve_type(te, &empty_subst)?;
                    if *mode == ParamMode::Mut {
                        if let ExprKind::Ident(vname) = &a.expr.kind
                            && let Some(b) = self.vars.get(vname).cloned()
                        {
                            mir_args.push((MirOperand::Local(b.mir_name), MirType::PtrI64));
                        } else {
                            return Err(err("`mut` method arg must be a variable"));
                        }
                    } else {
                        let av = self.lower_expr(&a.expr, Some(&pty))?;
                        if pty.is_aggregate() {
                            let cp = self.alloc_aggregate("marg_cp", &pty)?;
                            self.store_val_into_words(&av, &cp, 0)?;
                            mir_args.push((MirOperand::Local(cp), MirType::PtrI64));
                        } else if let LoweredVal::Scalar { op, .. } = av {
                            mir_args.push((op, pty.scalar_mir_type()));
                        }
                    }
                }
            }
        }

        let ret_ty = match &tmpl.decl.sig.ret_type {
            Some(rt) => self.index.resolve_type(rt, &empty_subst)?,
            None => ResolvedTy::Unit,
        };
        if ret_ty.is_aggregate() {
            let out_ptr = self.alloc_aggregate("mcall_ret", &ret_ty)?;
            mir_args.push((MirOperand::Local(out_ptr.clone()), MirType::PtrI64));
            self.emit(MirStmt::Call {
                dst: None,
                callee: callee_export,
                args: mir_args,
            });
            Ok(LoweredVal::AggregatePtr {
                ptr_local: out_ptr,
                ty: ret_ty,
            })
        } else if ret_ty == ResolvedTy::Unit {
            self.emit(MirStmt::Call {
                dst: None,
                callee: callee_export,
                args: mir_args,
            });
            Ok(LoweredVal::Unit)
        } else {
            let dst = self.fresh_local("mcall_v", ret_ty.scalar_mir_type());
            self.emit(MirStmt::Call {
                dst: Some(dst.clone()),
                callee: callee_export,
                args: mir_args,
            });
            Ok(LoweredVal::Scalar {
                op: MirOperand::Local(dst),
                ty: ret_ty,
            })
        }
    }
}

fn lower_single_fn(
    tmpl: &FnTemplate,
    export_name: &str,
    subst: &BTreeMap<String, ResolvedTy>,
    closure_bindings: &BTreeMap<String, (Vec<String>, Expr)>,
    index: &mut WorkspaceIndex,
) -> Result<MirFn, LowerError> {
    let sig = &tmpl.decl.sig;
    let ret_ty = match &sig.ret_type {
        Some(rt) => index.resolve_type(rt, subst)?,
        None => ResolvedTy::Unit,
    };

    let mut params = Vec::new();
    let mut vars = BTreeMap::new();
    let mut locals = BTreeMap::new();
    let mut entry_stmts = Vec::new();

    for p in &sig.params {
        match p {
            Param::Receiver { mode, .. } => {
                let sname = tmpl
                    .receiver_struct
                    .clone()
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
                vars.insert(
                    "self".into(),
                    VarBinding {
                        mir_name: "self_ptr".into(),
                        ty: ResolvedTy::Struct {
                            name: sname,
                            type_args: Vec::new(),
                        },
                        is_ptr_to_scalar: false,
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
                    name: name.clone(),
                    ty: MirType::PoolPtr,
                    readonly: !is_mut,
                    noalias: NoAliasJustification::DisjointStackPool,
                });
                vars.insert(
                    name.clone(),
                    VarBinding {
                        mir_name: name.clone(),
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
                        name: name.clone(),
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
                            mir_name: name.clone(),
                            ty: pty,
                            is_ptr_to_scalar: false,
                        },
                    );
                } else if *mode == ParamMode::Mut {
                    params.push(MirParam {
                        name: name.clone(),
                        ty: MirType::PtrI64,
                        readonly: false,
                        noalias: NoAliasJustification::MvsExclusiveMut,
                    });
                    vars.insert(
                        name.clone(),
                        VarBinding {
                            mir_name: name.clone(),
                            ty: pty,
                            is_ptr_to_scalar: true,
                        },
                    );
                } else {
                    let mty = pty.scalar_mir_type();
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
        subst,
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
        loop_stack: Vec::new(),
    };

    let body_val = lowerer.lower_block(&tmpl.decl.body, Some(&ret_ty))?;
    if !lowerer.terminated {
        lowerer.emit_return_val(body_val)?;
    }
    let locals_out = lowerer.locals.clone();
    let blocks = lowerer.finish();

    Ok(MirFn {
        name: tmpl.qname.clone(),
        export_name: export_name.to_string(),
        params,
        ret_ty: mir_ret_ty,
        locals: locals_out,
        blocks,
        proven_verified: tmpl.proven,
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

fn err(msg: impl Into<String>) -> LowerError {
    LowerError {
        message: msg.into(),
    }
}
