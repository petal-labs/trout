//! Deterministic Trout LIR runtime & bounded stack-pool executor.
//!
//! Provides exact zero-GC bounded stack-pool semantics (`StackPoolRuntime`) and
//! step-budgeted deterministic evaluation used both for Milestone 1 execution tests
//! (`prefix_sums`, `try_prefix_sums`) and for independent counterexample validation.

use std::collections::BTreeMap;
use trout_check::layout_of_slice;
use trout_syntax::ast::*;

#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    Int(i64),
    I128(i128),
    U128(u128),
    F32(f32),
    Float(f64),
    Bool(bool),
    Str(String),
    Slice(Vec<Val>),
    Result(Result<Box<Val>, Box<Val>>),
    Option(Option<Box<Val>>),
    PoolFull,
    Unit,
    Tuple(Vec<Val>),
}

impl Val {
    pub fn display_compact(&self) -> String {
        match self {
            Self::Int(n) => n.to_string(),
            Self::I128(n) => n.to_string(),
            Self::U128(n) => n.to_string(),
            Self::F32(f) => format!("{f}"),
            Self::Float(f) => format!("{f}"),
            Self::Bool(b) => b.to_string(),
            Self::Str(s) => format!("\"{s}\""),
            Self::Slice(xs) => {
                let parts: Vec<String> = xs.iter().take(8).map(Self::display_compact).collect();
                if xs.len() > 8 {
                    format!("[{}, ... (len={})]", parts.join(", "), xs.len())
                } else {
                    format!("[{}]", parts.join(", "))
                }
            }
            Self::Result(Ok(v)) => format!("Ok({})", v.display_compact()),
            Self::Result(Err(e)) => format!("Err({})", e.display_compact()),
            Self::Option(Some(v)) => format!("Some({})", v.display_compact()),
            Self::Option(None) => "None".to_string(),
            Self::PoolFull => "PoolFull".to_string(),
            Self::Unit => "()".to_string(),
            Self::Tuple(xs) => {
                let parts: Vec<String> = xs.iter().map(Self::display_compact).collect();
                format!("({})", parts.join(", "))
            }
        }
    }

    pub fn as_i64(&self) -> Result<i64, RuntimeTrap> {
        match self {
            Self::Int(n) => Ok(*n),
            other => Err(RuntimeTrap::TypeError(format!(
                "expected int, got {}",
                other.display_compact()
            ))),
        }
    }

    pub fn as_bool(&self) -> Result<bool, RuntimeTrap> {
        match self {
            Self::Bool(b) => Ok(*b),
            other => Err(RuntimeTrap::TypeError(format!(
                "expected bool, got {}",
                other.display_compact()
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeTrap {
    IntegerOverflow(String),
    DivisionByZero,
    IndexOutOfBounds { index: i64, len: usize },
    PoolExhausted { needed: u64, remaining: u64 },
    StepBudgetExceeded,
    UnknownSymbol(String),
    TypeError(String),
    Unsupported(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolFullErr;

/// Concrete bounded `@stack` bump pool mirroring Spec v0.1 §4.2 capacity math.
#[derive(Debug, Clone)]
pub struct StackPoolRuntime {
    pub capacity_bytes: u64,
    pub used_bytes: u64,
}

impl StackPoolRuntime {
    pub fn new(capacity_bytes: u64) -> Self {
        Self {
            capacity_bytes,
            used_bytes: 0,
        }
    }

    pub fn remaining(&self) -> u64 {
        self.capacity_bytes.saturating_sub(self.used_bytes)
    }

    /// Fallible allocation: leaves `used_bytes` strictly unchanged on `Err(PoolFullErr)`.
    pub fn try_alloc_slice(
        &mut self,
        elem_ty: &str,
        len: usize,
        init: Val,
    ) -> Result<Val, PoolFullErr> {
        let needed = layout_of_slice(elem_ty, len as u64).ok_or(PoolFullErr)?;
        if self.remaining() < needed {
            return Err(PoolFullErr);
        }
        self.used_bytes += needed;
        Ok(Val::Slice(vec![init; len]))
    }

    /// Proven-capacity infallible allocation: traps if caller violated `req p.remaining() >= layout_of`.
    pub fn alloc_slice(
        &mut self,
        elem_ty: &str,
        len: usize,
        init: Val,
    ) -> Result<Val, RuntimeTrap> {
        let needed = layout_of_slice(elem_ty, len as u64).ok_or(RuntimeTrap::IntegerOverflow(
            "layout_of overflow".to_string(),
        ))?;
        let rem = self.remaining();
        if rem < needed {
            return Err(RuntimeTrap::PoolExhausted {
                needed,
                remaining: rem,
            });
        }
        self.used_bytes += needed;
        Ok(Val::Slice(vec![init; len]))
    }
}

pub struct ExecContext<'a> {
    pub fns: BTreeMap<String, &'a FnDecl>,
    pub steps_left: usize,
}

impl<'a> ExecContext<'a> {
    pub fn from_files(files: &'a [SourceFile], step_budget: usize) -> Self {
        let mut fns = BTreeMap::new();
        for f in files {
            for item in &f.items {
                match &item.kind {
                    TopItemKind::Fn(decl) | TopItemKind::GhostFn(decl) => {
                        fns.insert(decl.sig.name.clone(), decl);
                    }
                    TopItemKind::Impl(imp) => {
                        for m in &imp.members {
                            if let ImplMemberKind::Fn(decl) | ImplMemberKind::GhostFn(decl) =
                                &m.kind
                            {
                                let symbol =
                                    trout_check::callable_keys::member_symbol(imp, &decl.sig.name);
                                fns.insert(symbol.replace('.', "::"), decl);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        Self {
            fns,
            steps_left: step_budget,
        }
    }

    pub fn call_fn(
        &mut self,
        name: &str,
        args: Vec<Val>,
        mut pool: Option<&mut StackPoolRuntime>,
    ) -> Result<Val, RuntimeTrap> {
        let decl = *self
            .fns
            .get(name)
            .ok_or_else(|| RuntimeTrap::UnknownSymbol(name.to_string()))?;

        let mut env: BTreeMap<String, Val> = BTreeMap::new();
        let mut pool_name: Option<String> = None;
        let mut arg_idx = 0;
        for p in &decl.sig.params {
            if let Param::Named { name, ty, .. } = p {
                match ty {
                    ParamType::StackPool => {
                        pool_name = Some(name.clone());
                    }
                    ParamType::Type(_) => {
                        let v = args.get(arg_idx).cloned().unwrap_or(Val::Unit);
                        env.insert(name.clone(), v);
                        arg_idx += 1;
                    }
                }
            }
        }

        match self.eval_block(&decl.body, &mut env, &pool_name, &mut pool)? {
            Flow::Val(v) | Flow::Return(v) => Ok(v),
            Flow::EarlyErr(e) => Ok(Val::Result(Err(Box::new(e)))),
        }
    }

    pub fn eval_contract_expr(
        &mut self,
        expr: &Expr,
        env: &BTreeMap<String, Val>,
        old_pool_rem: u64,
        cur_pool_rem: u64,
        pool_name: Option<&str>,
    ) -> Result<Val, RuntimeTrap> {
        let mut local_env = env.clone();
        let mut cur_pool = StackPoolRuntime::new(cur_pool_rem);
        let mut old_pool = StackPoolRuntime::new(old_pool_rem);
        let pname = pool_name.map(str::to_string);
        self.eval_expr_contract(expr, &mut local_env, &pname, &mut cur_pool, &mut old_pool)
    }

    fn tick(&mut self) -> Result<(), RuntimeTrap> {
        if self.steps_left == 0 {
            return Err(RuntimeTrap::StepBudgetExceeded);
        }
        self.steps_left -= 1;
        Ok(())
    }

    fn eval_block(
        &mut self,
        blk: &Block,
        env: &mut BTreeMap<String, Val>,
        pool_name: &Option<String>,
        pool: &mut Option<&mut StackPoolRuntime>,
    ) -> Result<Flow, RuntimeTrap> {
        for st in &blk.stmts {
            self.tick()?;
            match &st.kind {
                StmtKind::Let {
                    pattern, ty, value, ..
                } => {
                    let mut v = match self.eval_expr(value, env, pool_name, pool)? {
                        Flow::Val(v) => v,
                        other => return Ok(other),
                    };
                    if let Some(TypeExpr {
                        kind: TypeKind::Named { path, .. },
                        ..
                    }) = ty
                    {
                        v = coerce_val_to_type(v, path.last_ident());
                    }
                    bind_pattern(pattern, v, env)?;
                }
                StmtKind::Pool { .. } => {
                    // Local pool handled in caller/test harness
                }
                StmtKind::Assign { target, op, value } => {
                    let rhs = match self.eval_expr(value, env, pool_name, pool)? {
                        Flow::Val(v) => v,
                        other => return Ok(other),
                    };
                    match &target.kind {
                        ExprKind::Ident(var) => {
                            let new_v = if *op == AssignOp::Eq {
                                rhs
                            } else {
                                let cur = env
                                    .get(var)
                                    .cloned()
                                    .ok_or_else(|| RuntimeTrap::UnknownSymbol(var.clone()))?;
                                apply_assign_op(*op, cur, rhs)?
                            };
                            env.insert(var.clone(), new_v);
                        }
                        ExprKind::Bracket {
                            target: arr_expr,
                            items,
                        } => {
                            let ExprKind::Ident(arr_name) = &arr_expr.kind else {
                                return Err(RuntimeTrap::Unsupported("nested index assign".into()));
                            };
                            let Some(BracketItem::Expr(idx_expr)) = items.first() else {
                                return Err(RuntimeTrap::Unsupported("non-expr index".into()));
                            };
                            let idx = match self.eval_expr(idx_expr, env, pool_name, pool)? {
                                Flow::Val(v) => v.as_i64()?,
                                other => return Ok(other),
                            };
                            let Some(Val::Slice(elems)) = env.get_mut(arr_name) else {
                                return Err(RuntimeTrap::TypeError(format!(
                                    "`{arr_name}` is not a slice"
                                )));
                            };
                            if idx < 0 || (idx as usize) >= elems.len() {
                                return Err(RuntimeTrap::IndexOutOfBounds {
                                    index: idx,
                                    len: elems.len(),
                                });
                            }
                            let slot = &mut elems[idx as usize];
                            *slot = if *op == AssignOp::Eq {
                                rhs
                            } else {
                                apply_assign_op(*op, slot.clone(), rhs)?
                            };
                        }
                        _ => return Err(RuntimeTrap::Unsupported("assign target".into())),
                    }
                }
                StmtKind::Expr(e) => match self.eval_expr(e, env, pool_name, pool)? {
                    Flow::Val(_) => {}
                    other => return Ok(other),
                },
            }
        }
        if let Some(tail) = &blk.tail {
            self.eval_expr(tail, env, pool_name, pool)
        } else {
            Ok(Flow::Val(Val::Unit))
        }
    }

    fn eval_expr(
        &mut self,
        expr: &Expr,
        env: &mut BTreeMap<String, Val>,
        pool_name: &Option<String>,
        pool: &mut Option<&mut StackPoolRuntime>,
    ) -> Result<Flow, RuntimeTrap> {
        self.tick()?;
        match &expr.kind {
            ExprKind::IntLit(s) => {
                let clean = s.replace('_', "");
                if let Some(hex) = clean
                    .strip_prefix("0x")
                    .or_else(|| clean.strip_prefix("0X"))
                {
                    if let Ok(v) = i64::from_str_radix(hex, 16) {
                        return Ok(Flow::Val(Val::Int(v)));
                    }
                    if let Ok(v) = u128::from_str_radix(hex, 16) {
                        return Ok(Flow::Val(Val::U128(v)));
                    }
                    return Err(RuntimeTrap::IntegerOverflow(format!("int literal `{s}`")));
                }
                if let Ok(v) = clean.parse::<i64>() {
                    return Ok(Flow::Val(Val::Int(v)));
                }
                if let Ok(v) = clean.parse::<i128>() {
                    return Ok(Flow::Val(Val::I128(v)));
                }
                if let Ok(v) = clean.parse::<u128>() {
                    return Ok(Flow::Val(Val::U128(v)));
                }
                Err(RuntimeTrap::IntegerOverflow(format!("int literal `{s}`")))
            }
            ExprKind::FloatLit(s) => {
                let clean = s.replace('_', "");
                let f = clean
                    .parse::<f64>()
                    .map_err(|_| RuntimeTrap::TypeError(format!("bad float `{s}`")))?;
                Ok(Flow::Val(Val::Float(f)))
            }
            ExprKind::StringLit(s) => Ok(Flow::Val(Val::Str(s.clone()))),
            ExprKind::BoolLit(b) => Ok(Flow::Val(Val::Bool(*b))),
            ExprKind::Ident(name) => {
                if name == "PoolFull" {
                    return Ok(Flow::Val(Val::PoolFull));
                }
                env.get(name)
                    .cloned()
                    .map(Flow::Val)
                    .ok_or_else(|| RuntimeTrap::UnknownSymbol(name.clone()))
            }
            ExprKind::Path(path) => match path.display_str().as_str() {
                "i64::MIN" => Ok(Flow::Val(Val::Int(i64::MIN))),
                "i64::MAX" => Ok(Flow::Val(Val::Int(i64::MAX))),
                "i128::MIN" => Ok(Flow::Val(Val::I128(i128::MIN))),
                "i128::MAX" => Ok(Flow::Val(Val::I128(i128::MAX))),
                "u128::MIN" => Ok(Flow::Val(Val::U128(u128::MIN))),
                "u128::MAX" => Ok(Flow::Val(Val::U128(u128::MAX))),
                "f32::MIN" => Ok(Flow::Val(Val::F32(f32::MIN))),
                "f32::MAX" => Ok(Flow::Val(Val::F32(f32::MAX))),
                "f64::MIN" => Ok(Flow::Val(Val::Float(f64::MIN))),
                "f64::MAX" => Ok(Flow::Val(Val::Float(f64::MAX))),
                other => Err(RuntimeTrap::Unsupported(format!("path `{other}`"))),
            },
            ExprKind::Grouped(inner) => self.eval_expr(inner, env, pool_name, pool),
            ExprKind::Return(opt) => {
                let v = match opt {
                    Some(e) => match self.eval_expr(e, env, pool_name, pool)? {
                        Flow::Val(v) => v,
                        other => return Ok(other),
                    },
                    None => Val::Unit,
                };
                Ok(Flow::Return(v))
            }
            ExprKind::Try(inner) => {
                let v = match self.eval_expr(inner, env, pool_name, pool)? {
                    Flow::Val(v) => v,
                    other => return Ok(other),
                };
                match v {
                    Val::Result(Ok(ok)) => Ok(Flow::Val(*ok)),
                    Val::Result(Err(err)) => Ok(Flow::EarlyErr(*err)),
                    other => Err(RuntimeTrap::TypeError(format!(
                        "`?` requires Result, got {}",
                        other.display_compact()
                    ))),
                }
            }
            ExprKind::Unary { op, expr: inner } => {
                let v = match self.eval_expr(inner, env, pool_name, pool)? {
                    Flow::Val(v) => v,
                    other => return Ok(other),
                };
                match (op, v) {
                    (UnaryOp::Neg, Val::Int(n)) => n
                        .checked_neg()
                        .map(|x| Flow::Val(Val::Int(x)))
                        .ok_or_else(|| RuntimeTrap::IntegerOverflow("negation".into())),
                    (UnaryOp::Neg, Val::I128(n)) => n
                        .checked_neg()
                        .map(|x| Flow::Val(Val::I128(x)))
                        .ok_or_else(|| RuntimeTrap::IntegerOverflow("negation".into())),
                    (UnaryOp::Neg, Val::F32(f)) => Ok(Flow::Val(Val::F32(-f))),
                    (UnaryOp::Neg, Val::Float(f)) => Ok(Flow::Val(Val::Float(-f))),
                    (UnaryOp::Not, Val::Bool(b)) => Ok(Flow::Val(Val::Bool(!b))),
                    (UnaryOp::BitNot, Val::Int(n)) => Ok(Flow::Val(Val::Int(!n))),
                    (UnaryOp::BitNot, Val::I128(n)) => Ok(Flow::Val(Val::I128(!n))),
                    (UnaryOp::BitNot, Val::U128(n)) => Ok(Flow::Val(Val::U128(!n))),
                    _ => Err(RuntimeTrap::TypeError("invalid unary operand".into())),
                }
            }
            ExprKind::Binary { op, lhs, rhs } => {
                if *op == BinOp::And {
                    let l = match self.eval_expr(lhs, env, pool_name, pool)? {
                        Flow::Val(v) => v.as_bool()?,
                        other => return Ok(other),
                    };
                    if !l {
                        return Ok(Flow::Val(Val::Bool(false)));
                    }
                    let r = match self.eval_expr(rhs, env, pool_name, pool)? {
                        Flow::Val(v) => v.as_bool()?,
                        other => return Ok(other),
                    };
                    return Ok(Flow::Val(Val::Bool(r)));
                }
                if *op == BinOp::Or {
                    let l = match self.eval_expr(lhs, env, pool_name, pool)? {
                        Flow::Val(v) => v.as_bool()?,
                        other => return Ok(other),
                    };
                    if l {
                        return Ok(Flow::Val(Val::Bool(true)));
                    }
                    let r = match self.eval_expr(rhs, env, pool_name, pool)? {
                        Flow::Val(v) => v.as_bool()?,
                        other => return Ok(other),
                    };
                    return Ok(Flow::Val(Val::Bool(r)));
                }
                let l = match self.eval_expr(lhs, env, pool_name, pool)? {
                    Flow::Val(v) => v,
                    other => return Ok(other),
                };
                let r = match self.eval_expr(rhs, env, pool_name, pool)? {
                    Flow::Val(v) => v,
                    other => return Ok(other),
                };
                eval_bin_op(*op, l, r).map(Flow::Val)
            }
            ExprKind::Cast { expr: inner, ty } => {
                let v = match self.eval_expr(inner, env, pool_name, pool)? {
                    Flow::Val(v) => v,
                    other => return Ok(other),
                };
                let target_name = match &ty.kind {
                    TypeKind::Named { path, .. } => path.last_ident(),
                    _ => "",
                };
                Ok(Flow::Val(coerce_val_to_type(v, target_name)))
            }
            ExprKind::If {
                cond,
                then_branch,
                else_branch,
            } => {
                let c = match self.eval_expr(cond, env, pool_name, pool)? {
                    Flow::Val(v) => v.as_bool()?,
                    other => return Ok(other),
                };
                if c {
                    self.eval_block(then_branch, env, pool_name, pool)
                } else if let Some(el) = else_branch {
                    self.eval_expr(el, env, pool_name, pool)
                } else {
                    Ok(Flow::Val(Val::Unit))
                }
            }
            ExprKind::Block(b) => self.eval_block(b, env, pool_name, pool),
            ExprKind::For {
                var, iter, body, ..
            } => {
                let ExprKind::Binary {
                    op: BinOp::Range,
                    lhs,
                    rhs,
                } = &iter.kind
                else {
                    return Err(RuntimeTrap::Unsupported("non-range for iterator".into()));
                };
                let lo = match self.eval_expr(lhs, env, pool_name, pool)? {
                    Flow::Val(v) => v.as_i64()?,
                    other => return Ok(other),
                };
                let hi = match self.eval_expr(rhs, env, pool_name, pool)? {
                    Flow::Val(v) => v.as_i64()?,
                    other => return Ok(other),
                };
                for cur in lo..hi {
                    self.tick()?;
                    env.insert(var.clone(), Val::Int(cur));
                    match self.eval_block(body, env, pool_name, pool)? {
                        Flow::Val(_) => {}
                        other => return Ok(other),
                    }
                }
                Ok(Flow::Val(Val::Unit))
            }
            ExprKind::Field { target, name } => {
                let v = match self.eval_expr(target, env, pool_name, pool)? {
                    Flow::Val(v) => v,
                    other => return Ok(other),
                };
                match (v, name.as_str()) {
                    (Val::Slice(xs), "len") => Ok(Flow::Val(Val::Int(xs.len() as i64))),
                    (other, f) => Err(RuntimeTrap::TypeError(format!(
                        "no field `.{f}` on {}",
                        other.display_compact()
                    ))),
                }
            }
            ExprKind::Bracket { target, items } => {
                let Some(BracketItem::Expr(idx_expr)) = items.first() else {
                    return Err(RuntimeTrap::Unsupported("non-expr bracket index".into()));
                };
                // A read-only index cannot change the selected local. Avoid copying
                // the entire input slice for every read during long witness replays.
                // Keep the original left-to-right snapshot for effectful indices.
                let local = match &target.kind {
                    ExprKind::Ident(name)
                        if name != "PoolFull"
                            && matches!(env.get(name), Some(Val::Slice(_)))
                            && simple_index(idx_expr) =>
                    {
                        Some(name)
                    }
                    _ => None,
                };
                let snapshot = if local.is_none() {
                    match self.eval_expr(target, env, pool_name, pool)? {
                        Flow::Val(v) => Some(v),
                        other => return Ok(other),
                    }
                } else {
                    self.tick()?;
                    None
                };
                let idx = match self.eval_expr(idx_expr, env, pool_name, pool)? {
                    Flow::Val(v) => v.as_i64()?,
                    other => return Ok(other),
                };
                let arr = snapshot
                    .as_ref()
                    .or_else(|| env.get(local?))
                    .ok_or_else(|| RuntimeTrap::TypeError("missing slice".into()))?;
                match arr {
                    Val::Slice(xs) => {
                        if idx < 0 || (idx as usize) >= xs.len() {
                            return Err(RuntimeTrap::IndexOutOfBounds {
                                index: idx,
                                len: xs.len(),
                            });
                        }
                        Ok(Flow::Val(xs[idx as usize].clone()))
                    }
                    other => Err(RuntimeTrap::TypeError(format!(
                        "cannot index {}",
                        other.display_compact()
                    ))),
                }
            }
            ExprKind::Call { callee, args } => {
                // Builtin `layout_of[T](n)`
                if let ExprKind::Bracket { target, items } = &callee.kind {
                    if let ExprKind::Ident(fn_name) = &target.kind
                        && fn_name == "layout_of"
                    {
                        let elem_ty = extract_bracket_type_name(items).unwrap_or("i64");
                        let n = match self.eval_expr(&args[0].expr, env, pool_name, pool)? {
                            Flow::Val(v) => v.as_i64()?,
                            other => return Ok(other),
                        };
                        if n < 0 {
                            return Err(RuntimeTrap::IntegerOverflow("negative len".into()));
                        }
                        let bytes = layout_of_slice(elem_ty, n as u64).ok_or_else(|| {
                            RuntimeTrap::IntegerOverflow("layout_of overflow".into())
                        })?;
                        return Ok(Flow::Val(Val::Int(bytes as i64)));
                    }
                    // Pool method `p.alloc_slice[T](len, init)` or `p.try_alloc_slice[T](len, init)`
                    if let ExprKind::Field {
                        target: recv,
                        name: method,
                    } = &target.kind
                        && let ExprKind::Ident(pname) = &recv.kind
                        && pool_name.as_deref() == Some(pname.as_str())
                    {
                        let elem_ty = extract_bracket_type_name(items).unwrap_or("i64");
                        let len = match self.eval_expr(&args[0].expr, env, pool_name, pool)? {
                            Flow::Val(v) => v.as_i64()?,
                            other => return Ok(other),
                        };
                        let init = match self.eval_expr(&args[1].expr, env, pool_name, pool)? {
                            Flow::Val(v) => v,
                            other => return Ok(other),
                        };
                        if len < 0 {
                            return Err(RuntimeTrap::IntegerOverflow("negative slice len".into()));
                        }
                        let Some(p_rt) = pool.as_deref_mut() else {
                            return Err(RuntimeTrap::Unsupported("missing stack pool".into()));
                        };
                        return match method.as_str() {
                            "alloc_slice" => {
                                p_rt.alloc_slice(elem_ty, len as usize, init).map(Flow::Val)
                            }
                            "try_alloc_slice" => {
                                match p_rt.try_alloc_slice(elem_ty, len as usize, init) {
                                    Ok(slice) => Ok(Flow::Val(Val::Result(Ok(Box::new(slice))))),
                                    Err(PoolFullErr) => {
                                        Ok(Flow::Val(Val::Result(Err(Box::new(Val::PoolFull)))))
                                    }
                                }
                            }
                            _ => Err(RuntimeTrap::Unsupported(format!("pool method `{method}`"))),
                        };
                    }
                }

                // Method calls without generic brackets: `p.remaining()`, `out.freeze()`, `f.is_finite()`, `f.abs()`
                if let ExprKind::Field { target, name } = &callee.kind {
                    if let ExprKind::Ident(pname) = &target.kind
                        && pool_name.as_deref() == Some(pname.as_str())
                        && name == "remaining"
                    {
                        let rem = pool.as_deref().map(|p| p.remaining()).unwrap_or(0);
                        return Ok(Flow::Val(Val::Int(rem as i64)));
                    }
                    let recv = match self.eval_expr(target, env, pool_name, pool)? {
                        Flow::Val(v) => v,
                        other => return Ok(other),
                    };
                    match (recv, name.as_str()) {
                        (v @ Val::Slice(_), "freeze") => return Ok(Flow::Val(v)),
                        (Val::F32(f), "is_finite") => {
                            return Ok(Flow::Val(Val::Bool(f.is_finite())));
                        }
                        (Val::F32(f), "abs") => return Ok(Flow::Val(Val::F32(f.abs()))),
                        (Val::Float(f), "is_finite") => {
                            return Ok(Flow::Val(Val::Bool(f.is_finite())));
                        }
                        (Val::Float(f), "abs") => return Ok(Flow::Val(Val::Float(f.abs()))),
                        (other, m) => {
                            return Err(RuntimeTrap::Unsupported(format!(
                                "method `.{m}` on {}",
                                other.display_compact()
                            )));
                        }
                    }
                }

                // Direct function / constructor calls: `Ok(...)`, `Err(...)`, user functions
                let symbol = match &callee.kind {
                    ExprKind::Ident(n) => Some(std::borrow::Cow::Borrowed(n.as_str())),
                    ExprKind::Path(p) => Some(p.owner_key()),
                    _ => None,
                };
                if let Some(fn_name) = symbol.as_deref() {
                    if fn_name == "Ok" {
                        let v = match self.eval_expr(&args[0].expr, env, pool_name, pool)? {
                            Flow::Val(v) => v,
                            other => return Ok(other),
                        };
                        return Ok(Flow::Val(Val::Result(Ok(Box::new(v)))));
                    }
                    if fn_name == "Err" {
                        let v = match self.eval_expr(&args[0].expr, env, pool_name, pool)? {
                            Flow::Val(v) => v,
                            other => return Ok(other),
                        };
                        return Ok(Flow::Val(Val::Result(Err(Box::new(v)))));
                    }
                    let mut eval_args = Vec::new();
                    for a in args {
                        if let ExprKind::Ident(n) = &a.expr.kind
                            && pool_name.as_deref() == Some(n.as_str())
                        {
                            continue;
                        }
                        match self.eval_expr(&a.expr, env, pool_name, pool)? {
                            Flow::Val(v) => eval_args.push(v),
                            other => return Ok(other),
                        }
                    }
                    let res = self.call_fn(fn_name, eval_args, pool.as_deref_mut())?;
                    return Ok(Flow::Val(res));
                }

                Err(RuntimeTrap::Unsupported("complex callee".into()))
            }
            _ => Err(RuntimeTrap::Unsupported(format!(
                "unsupported expr in LIR eval: {:?}",
                expr.kind
            ))),
        }
    }

    fn eval_expr_contract(
        &mut self,
        expr: &Expr,
        env: &mut BTreeMap<String, Val>,
        pool_name: &Option<String>,
        cur_pool: &mut StackPoolRuntime,
        old_pool: &mut StackPoolRuntime,
    ) -> Result<Val, RuntimeTrap> {
        self.tick()?;
        match &expr.kind {
            ExprKind::Old(inner) => {
                let mut opt = Some(&mut *old_pool);
                match self.eval_expr(inner, env, pool_name, &mut opt)? {
                    Flow::Val(v) => Ok(v),
                    _ => Err(RuntimeTrap::Unsupported("control flow in old()".into())),
                }
            }
            ExprKind::Quant {
                kind,
                var,
                domain,
                body,
            } => {
                let ExprKind::Binary {
                    op: BinOp::Range,
                    lhs,
                    rhs,
                } = &domain.kind
                else {
                    return Err(RuntimeTrap::Unsupported("non-range quantifier".into()));
                };
                let lo = self
                    .eval_expr_contract(lhs, env, pool_name, cur_pool, old_pool)?
                    .as_i64()?;
                let hi = self
                    .eval_expr_contract(rhs, env, pool_name, cur_pool, old_pool)?
                    .as_i64()?;
                for i in lo..hi {
                    env.insert(var.clone(), Val::Int(i));
                    let b = self
                        .eval_expr_contract(body, env, pool_name, cur_pool, old_pool)?
                        .as_bool()?;
                    match (kind, b) {
                        (QuantKind::Forall, false) => return Ok(Val::Bool(false)),
                        (QuantKind::Exists, true) => return Ok(Val::Bool(true)),
                        _ => {}
                    }
                }
                Ok(Val::Bool(matches!(kind, QuantKind::Forall)))
            }
            ExprKind::Match { scrutinee, arms } => {
                let scrut =
                    self.eval_expr_contract(scrutinee, env, pool_name, cur_pool, old_pool)?;
                for arm in arms {
                    let mut arm_env = env.clone();
                    if match_pattern(&arm.pattern, &scrut, &mut arm_env) {
                        return self.eval_expr_contract(
                            &arm.body,
                            &mut arm_env,
                            pool_name,
                            cur_pool,
                            old_pool,
                        );
                    }
                }
                Ok(Val::Bool(false))
            }
            ExprKind::If {
                cond,
                then_branch,
                else_branch,
            } => {
                let c = self
                    .eval_expr_contract(cond, env, pool_name, cur_pool, old_pool)?
                    .as_bool()?;
                if c {
                    if let Some(tail) = &then_branch.tail {
                        self.eval_expr_contract(tail, env, pool_name, cur_pool, old_pool)
                    } else {
                        Ok(Val::Unit)
                    }
                } else if let Some(el) = else_branch {
                    if let ExprKind::Block(b) = &el.kind
                        && let Some(tail) = &b.tail
                    {
                        self.eval_expr_contract(tail, env, pool_name, cur_pool, old_pool)
                    } else {
                        self.eval_expr_contract(el, env, pool_name, cur_pool, old_pool)
                    }
                } else {
                    Ok(Val::Unit)
                }
            }
            ExprKind::Binary { op, lhs, rhs } => {
                if *op == BinOp::And {
                    let l = self
                        .eval_expr_contract(lhs, env, pool_name, cur_pool, old_pool)?
                        .as_bool()?;
                    if !l {
                        return Ok(Val::Bool(false));
                    }
                    let r = self
                        .eval_expr_contract(rhs, env, pool_name, cur_pool, old_pool)?
                        .as_bool()?;
                    return Ok(Val::Bool(r));
                }
                if *op == BinOp::Or {
                    let l = self
                        .eval_expr_contract(lhs, env, pool_name, cur_pool, old_pool)?
                        .as_bool()?;
                    if l {
                        return Ok(Val::Bool(true));
                    }
                    let r = self
                        .eval_expr_contract(rhs, env, pool_name, cur_pool, old_pool)?
                        .as_bool()?;
                    return Ok(Val::Bool(r));
                }
                let l = self.eval_expr_contract(lhs, env, pool_name, cur_pool, old_pool)?;
                let r = self.eval_expr_contract(rhs, env, pool_name, cur_pool, old_pool)?;
                eval_bin_op(*op, l, r)
            }
            ExprKind::Grouped(inner) => {
                self.eval_expr_contract(inner, env, pool_name, cur_pool, old_pool)
            }
            _ => {
                let mut opt = Some(&mut *cur_pool);
                match self.eval_expr(expr, env, pool_name, &mut opt)? {
                    Flow::Val(v) => Ok(v),
                    _ => Err(RuntimeTrap::Unsupported("control flow in contract".into())),
                }
            }
        }
    }
}

fn simple_index(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Ident(_) | ExprKind::IntLit(_) => true,
        ExprKind::Binary { lhs, rhs, .. } => simple_index(lhs) && simple_index(rhs),
        _ => false,
    }
}

enum Flow {
    Val(Val),
    Return(Val),
    EarlyErr(Val),
}

fn bind_pattern(
    pat: &Pattern,
    val: Val,
    env: &mut BTreeMap<String, Val>,
) -> Result<(), RuntimeTrap> {
    match pat {
        Pattern::Ident(s, _) | Pattern::MutIdent(s, _) => {
            env.insert(s.clone(), val);
            Ok(())
        }
        Pattern::Wildcard(_) => Ok(()),
        Pattern::IntLit(..) | Pattern::BoolLit(..) => {
            Err(RuntimeTrap::Unsupported("literal let pattern".into()))
        }
        Pattern::Tuple(ps, _) => {
            if let Val::Tuple(vs) = val {
                for (p, v) in ps.iter().zip(vs) {
                    bind_pattern(p, v, env)?;
                }
                Ok(())
            } else {
                Err(RuntimeTrap::TypeError("tuple pattern mismatch".into()))
            }
        }
        Pattern::Variant { .. } => Err(RuntimeTrap::Unsupported("variant let pattern".into())),
    }
}

fn match_pattern(pat: &Pattern, val: &Val, env: &mut BTreeMap<String, Val>) -> bool {
    match pat {
        Pattern::Wildcard(_) => true,
        Pattern::IntLit(s, _) => {
            let clean = s.replace('_', "");
            match val {
                Val::Int(v) => clean.parse::<i64>().is_ok_and(|n| n == *v),
                Val::I128(v) => clean.parse::<i128>().is_ok_and(|n| n == *v),
                Val::U128(v) => clean.parse::<u128>().is_ok_and(|n| n == *v),
                _ => false,
            }
        }
        Pattern::BoolLit(b, _) => matches!(val, Val::Bool(v) if v == b),
        Pattern::Ident(s, _) | Pattern::MutIdent(s, _) => {
            env.insert(s.clone(), val.clone());
            true
        }
        Pattern::Variant { path, args, .. } => match (path.last_ident(), val) {
            ("Ok", Val::Result(Ok(inner))) => {
                args.first().is_none_or(|p| match_pattern(p, inner, env))
            }
            ("Err", Val::Result(Err(inner))) => {
                args.first().is_none_or(|p| match_pattern(p, inner, env))
            }
            ("Some", Val::Option(Some(inner))) => {
                args.first().is_none_or(|p| match_pattern(p, inner, env))
            }
            ("None", Val::Option(None)) => true,
            _ => false,
        },
        Pattern::Tuple(ps, _) => {
            if let Val::Tuple(vs) = val
                && ps.len() == vs.len()
            {
                ps.iter().zip(vs).all(|(p, v)| match_pattern(p, v, env))
            } else {
                false
            }
        }
    }
}

fn apply_assign_op(op: AssignOp, lhs: Val, rhs: Val) -> Result<Val, RuntimeTrap> {
    let bin = match op {
        AssignOp::Eq => return Ok(rhs),
        AssignOp::PlusEq => BinOp::Add,
        AssignOp::MinusEq => BinOp::Sub,
        AssignOp::StarEq => BinOp::Mul,
        AssignOp::SlashEq => BinOp::Div,
    };
    eval_bin_op(bin, lhs, rhs)
}

fn coerce_val_to_type(v: Val, target_name: &str) -> Val {
    match (v, target_name) {
        (Val::Int(n), "f32") => Val::F32(n as f32),
        (Val::Int(n), "f64" | "real") => Val::Float(n as f64),
        (Val::Int(n), "i128") => Val::I128(i128::from(n)),
        (Val::Int(n), "u128") => Val::U128(n as u64 as u128),
        (Val::Int(n), "i8") => Val::Int(i64::from(n as i8)),
        (Val::Int(n), "i16") => Val::Int(i64::from(n as i16)),
        (Val::Int(n), "i32") => Val::Int(i64::from(n as i32)),
        (Val::Int(n), "u8") => Val::Int(i64::from(n as u8)),
        (Val::Int(n), "u16") => Val::Int(i64::from(n as u16)),
        (Val::Int(n), "u32") => Val::Int(i64::from(n as u32)),
        (Val::Int(n), "i64" | "isize" | "usize" | "u64" | "int") => Val::Int(n),
        (Val::I128(n), "i128") => Val::I128(n),
        (Val::I128(n), "u128") => Val::U128(n as u128),
        (Val::I128(n), "f32") => Val::F32(n as f32),
        (Val::I128(n), "f64" | "real") => Val::Float(n as f64),
        (Val::I128(n), "i8") => Val::Int(i64::from(n as i8)),
        (Val::I128(n), "i16") => Val::Int(i64::from(n as i16)),
        (Val::I128(n), "i32") => Val::Int(i64::from(n as i32)),
        (Val::I128(n), "u8") => Val::Int(i64::from(n as u8)),
        (Val::I128(n), "u16") => Val::Int(i64::from(n as u16)),
        (Val::I128(n), "u32") => Val::Int(i64::from(n as u32)),
        (Val::I128(n), "i64" | "isize" | "u64" | "usize" | "int") => Val::Int(n as i64),
        (Val::U128(n), "u128") => Val::U128(n),
        (Val::U128(n), "i128") => Val::I128(n as i128),
        (Val::U128(n), "f32") => Val::F32(n as f32),
        (Val::U128(n), "f64" | "real") => Val::Float(n as f64),
        (Val::U128(n), "i8") => Val::Int(i64::from(n as i8)),
        (Val::U128(n), "i16") => Val::Int(i64::from(n as i16)),
        (Val::U128(n), "i32") => Val::Int(i64::from(n as i32)),
        (Val::U128(n), "u8") => Val::Int(i64::from(n as u8)),
        (Val::U128(n), "u16") => Val::Int(i64::from(n as u16)),
        (Val::U128(n), "u32") => Val::Int(i64::from(n as u32)),
        (Val::U128(n), "i64" | "isize" | "u64" | "usize" | "int") => Val::Int(n as i64),
        (Val::F32(f), "f32") => Val::F32(f),
        (Val::F32(f), "f64" | "real") => Val::Float(f64::from(f)),
        (Val::F32(f), "i128") => Val::I128(f as i128),
        (Val::F32(f), "u128") => Val::U128(f as u128),
        (Val::F32(f), "i8" | "i16" | "i32" | "i64" | "isize" | "int") => Val::Int(f as i64),
        (Val::F32(f), "u8" | "u16" | "u32" | "u64" | "usize") => Val::Int((f as u64) as i64),
        (Val::Float(f), "f32") => Val::F32(f as f32),
        (Val::Float(f), "f64" | "real") => Val::Float(f),
        (Val::Float(f), "i128") => Val::I128(f as i128),
        (Val::Float(f), "u128") => Val::U128(f as u128),
        (Val::Float(f), "i8" | "i16" | "i32" | "i64" | "isize" | "int") => Val::Int(f as i64),
        (Val::Float(f), "u8" | "u16" | "u32" | "u64" | "usize") => Val::Int((f as u64) as i64),
        (other, _) => other,
    }
}

fn eval_bin_op(op: BinOp, lhs: Val, rhs: Val) -> Result<Val, RuntimeTrap> {
    let (lhs, rhs) = match (lhs, rhs) {
        (Val::I128(a), Val::Int(b)) => (Val::I128(a), Val::I128(i128::from(b))),
        (Val::Int(a), Val::I128(b)) => (Val::I128(i128::from(a)), Val::I128(b)),
        (Val::U128(a), Val::Int(b)) => (Val::U128(a), Val::U128(b as u64 as u128)),
        (Val::Int(a), Val::U128(b)) => (Val::U128(a as u64 as u128), Val::U128(b)),
        (Val::F32(a), Val::Float(b)) => (Val::F32(a), Val::F32(b as f32)),
        (Val::Float(a), Val::F32(b)) => (Val::F32(a as f32), Val::F32(b)),
        pair => pair,
    };
    match (lhs, rhs) {
        (Val::Int(a), Val::Int(b)) => Ok(match op {
            BinOp::Add => Val::Int(
                a.checked_add(b)
                    .ok_or_else(|| RuntimeTrap::IntegerOverflow(format!("{a} + {b}")))?,
            ),
            BinOp::Sub => Val::Int(
                a.checked_sub(b)
                    .ok_or_else(|| RuntimeTrap::IntegerOverflow(format!("{a} - {b}")))?,
            ),
            BinOp::Mul => Val::Int(
                a.checked_mul(b)
                    .ok_or_else(|| RuntimeTrap::IntegerOverflow(format!("{a} * {b}")))?,
            ),
            BinOp::Div => {
                if b == 0 {
                    return Err(RuntimeTrap::DivisionByZero);
                }
                Val::Int(
                    a.checked_div(b)
                        .ok_or_else(|| RuntimeTrap::IntegerOverflow(format!("{a} / {b}")))?,
                )
            }
            BinOp::Rem => {
                if b == 0 {
                    return Err(RuntimeTrap::DivisionByZero);
                }
                Val::Int(a.wrapping_rem(b))
            }
            BinOp::AddWrap => Val::Int(a.wrapping_add(b)),
            BinOp::SubWrap => Val::Int(a.wrapping_sub(b)),
            BinOp::MulWrap => Val::Int(a.wrapping_mul(b)),
            BinOp::AddSat => Val::Int(a.saturating_add(b)),
            BinOp::SubSat => Val::Int(a.saturating_sub(b)),
            BinOp::MulSat => Val::Int(a.saturating_mul(b)),
            BinOp::AddChk => Val::Option(a.checked_add(b).map(|x| Box::new(Val::Int(x)))),
            BinOp::SubChk => Val::Option(a.checked_sub(b).map(|x| Box::new(Val::Int(x)))),
            BinOp::MulChk => Val::Option(a.checked_mul(b).map(|x| Box::new(Val::Int(x)))),
            BinOp::BitAnd => Val::Int(a & b),
            BinOp::BitOr => Val::Int(a | b),
            BinOp::BitXor => Val::Int(a ^ b),
            BinOp::Shl => Val::Int(a.wrapping_shl(b as u32)),
            BinOp::Shr => Val::Int(a.wrapping_shr(b as u32)),
            BinOp::Eq => Val::Bool(a == b),
            BinOp::Ne => Val::Bool(a != b),
            BinOp::Lt => Val::Bool(a < b),
            BinOp::Le => Val::Bool(a <= b),
            BinOp::Gt => Val::Bool(a > b),
            BinOp::Ge => Val::Bool(a >= b),
            _ => return Err(RuntimeTrap::Unsupported(format!("int binop {op:?}"))),
        }),
        (Val::I128(a), Val::I128(b)) => Ok(match op {
            BinOp::Add => Val::I128(
                a.checked_add(b)
                    .ok_or_else(|| RuntimeTrap::IntegerOverflow(format!("{a} + {b}")))?,
            ),
            BinOp::Sub => Val::I128(
                a.checked_sub(b)
                    .ok_or_else(|| RuntimeTrap::IntegerOverflow(format!("{a} - {b}")))?,
            ),
            BinOp::Mul => Val::I128(
                a.checked_mul(b)
                    .ok_or_else(|| RuntimeTrap::IntegerOverflow(format!("{a} * {b}")))?,
            ),
            BinOp::Div => {
                if b == 0 {
                    return Err(RuntimeTrap::DivisionByZero);
                }
                Val::I128(
                    a.checked_div(b)
                        .ok_or_else(|| RuntimeTrap::IntegerOverflow(format!("{a} / {b}")))?,
                )
            }
            BinOp::Rem => {
                if b == 0 {
                    return Err(RuntimeTrap::DivisionByZero);
                }
                Val::I128(a.wrapping_rem(b))
            }
            BinOp::AddWrap => Val::I128(a.wrapping_add(b)),
            BinOp::SubWrap => Val::I128(a.wrapping_sub(b)),
            BinOp::MulWrap => Val::I128(a.wrapping_mul(b)),
            BinOp::AddSat => Val::I128(a.saturating_add(b)),
            BinOp::SubSat => Val::I128(a.saturating_sub(b)),
            BinOp::MulSat => Val::I128(a.saturating_mul(b)),
            BinOp::AddChk => Val::Option(a.checked_add(b).map(|x| Box::new(Val::I128(x)))),
            BinOp::SubChk => Val::Option(a.checked_sub(b).map(|x| Box::new(Val::I128(x)))),
            BinOp::MulChk => Val::Option(a.checked_mul(b).map(|x| Box::new(Val::I128(x)))),
            BinOp::BitAnd => Val::I128(a & b),
            BinOp::BitOr => Val::I128(a | b),
            BinOp::BitXor => Val::I128(a ^ b),
            BinOp::Shl => Val::I128(a.wrapping_shl(b as u32)),
            BinOp::Shr => Val::I128(a.wrapping_shr(b as u32)),
            BinOp::Eq => Val::Bool(a == b),
            BinOp::Ne => Val::Bool(a != b),
            BinOp::Lt => Val::Bool(a < b),
            BinOp::Le => Val::Bool(a <= b),
            BinOp::Gt => Val::Bool(a > b),
            BinOp::Ge => Val::Bool(a >= b),
            _ => return Err(RuntimeTrap::Unsupported(format!("i128 binop {op:?}"))),
        }),
        (Val::U128(a), Val::U128(b)) => Ok(match op {
            BinOp::Add => Val::U128(
                a.checked_add(b)
                    .ok_or_else(|| RuntimeTrap::IntegerOverflow(format!("{a} + {b}")))?,
            ),
            BinOp::Sub => Val::U128(
                a.checked_sub(b)
                    .ok_or_else(|| RuntimeTrap::IntegerOverflow(format!("{a} - {b}")))?,
            ),
            BinOp::Mul => Val::U128(
                a.checked_mul(b)
                    .ok_or_else(|| RuntimeTrap::IntegerOverflow(format!("{a} * {b}")))?,
            ),
            BinOp::Div => {
                if b == 0 {
                    return Err(RuntimeTrap::DivisionByZero);
                }
                Val::U128(a / b)
            }
            BinOp::Rem => {
                if b == 0 {
                    return Err(RuntimeTrap::DivisionByZero);
                }
                Val::U128(a % b)
            }
            BinOp::AddWrap => Val::U128(a.wrapping_add(b)),
            BinOp::SubWrap => Val::U128(a.wrapping_sub(b)),
            BinOp::MulWrap => Val::U128(a.wrapping_mul(b)),
            BinOp::AddSat => Val::U128(a.saturating_add(b)),
            BinOp::SubSat => Val::U128(a.saturating_sub(b)),
            BinOp::MulSat => Val::U128(a.saturating_mul(b)),
            BinOp::AddChk => Val::Option(a.checked_add(b).map(|x| Box::new(Val::U128(x)))),
            BinOp::SubChk => Val::Option(a.checked_sub(b).map(|x| Box::new(Val::U128(x)))),
            BinOp::MulChk => Val::Option(a.checked_mul(b).map(|x| Box::new(Val::U128(x)))),
            BinOp::BitAnd => Val::U128(a & b),
            BinOp::BitOr => Val::U128(a | b),
            BinOp::BitXor => Val::U128(a ^ b),
            BinOp::Shl => Val::U128(a.wrapping_shl(b as u32)),
            BinOp::Shr => Val::U128(a.wrapping_shr(b as u32)),
            BinOp::Eq => Val::Bool(a == b),
            BinOp::Ne => Val::Bool(a != b),
            BinOp::Lt => Val::Bool(a < b),
            BinOp::Le => Val::Bool(a <= b),
            BinOp::Gt => Val::Bool(a > b),
            BinOp::Ge => Val::Bool(a >= b),
            _ => return Err(RuntimeTrap::Unsupported(format!("u128 binop {op:?}"))),
        }),
        (Val::F32(a), Val::F32(b)) => Ok(match op {
            BinOp::Add => Val::F32(a + b),
            BinOp::Sub => Val::F32(a - b),
            BinOp::Mul => Val::F32(a * b),
            BinOp::Div => Val::F32(a / b),
            BinOp::Eq => Val::Bool(a == b),
            BinOp::Ne => Val::Bool(a != b),
            BinOp::Lt => Val::Bool(a < b),
            BinOp::Le => Val::Bool(a <= b),
            BinOp::Gt => Val::Bool(a > b),
            BinOp::Ge => Val::Bool(a >= b),
            _ => return Err(RuntimeTrap::Unsupported(format!("f32 binop {op:?}"))),
        }),
        (Val::Float(a), Val::Float(b)) => Ok(match op {
            BinOp::Add => Val::Float(a + b),
            BinOp::Sub => Val::Float(a - b),
            BinOp::Mul => Val::Float(a * b),
            BinOp::Div => Val::Float(a / b),
            BinOp::Eq => Val::Bool(a == b),
            BinOp::Ne => Val::Bool(a != b),
            BinOp::Lt => Val::Bool(a < b),
            BinOp::Le => Val::Bool(a <= b),
            BinOp::Gt => Val::Bool(a > b),
            BinOp::Ge => Val::Bool(a >= b),
            _ => return Err(RuntimeTrap::Unsupported(format!("float binop {op:?}"))),
        }),
        (Val::Bool(a), Val::Bool(b)) => Ok(match op {
            BinOp::Eq => Val::Bool(a == b),
            BinOp::Ne => Val::Bool(a != b),
            _ => return Err(RuntimeTrap::Unsupported(format!("bool binop {op:?}"))),
        }),
        (l, r) => Err(RuntimeTrap::TypeError(format!(
            "type mismatch in {op:?}: {} vs {}",
            l.display_compact(),
            r.display_compact()
        ))),
    }
}

fn extract_bracket_type_name(items: &[BracketItem]) -> Option<&str> {
    match items.first()? {
        BracketItem::Type(t) => match &t.kind {
            TypeKind::Named { path, .. } => Some(path.last_ident()),
            _ => None,
        },
        BracketItem::Expr(e) => match &e.kind {
            ExprKind::Ident(s) => Some(s.as_str()),
            _ => None,
        },
        BracketItem::Effect(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use trout_syntax::parse_source;

    #[test]
    fn local_slice_reads_preserve_budget_and_left_to_right_evaluation() {
        let file = parse_source(
            "fn read(xs: Slice[i64], i: i64) -> i64 { xs[i] }
             fn change(mut xs: Slice[i64]) -> i64 { xs[{ xs[0] = 9
                                                        0 }] }",
        )
        .unwrap();
        let files = [file];
        let mut exec = ExecContext::from_files(&files, 3);
        let xs = Val::Slice(vec![Val::Int(4)]);
        assert_eq!(
            exec.call_fn("read", vec![xs.clone(), Val::Int(0)], None)
                .unwrap(),
            Val::Int(4)
        );
        assert_eq!(exec.steps_left, 0);
        exec.steps_left = 2;
        assert!(matches!(
            exec.call_fn("read", vec![xs.clone(), Val::Int(0)], None),
            Err(RuntimeTrap::StepBudgetExceeded)
        ));
        exec.steps_left = 100;
        assert_eq!(exec.call_fn("change", vec![xs], None).unwrap(), Val::Int(4));
    }

    #[test]
    fn prefix_sums_executes_empty_exact_fit_and_one_byte_short() {
        let impl_src = std::fs::read_to_string(
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join("examples/prefix_sums/prefix.tr"),
        )
        .unwrap();
        let file = parse_source(&impl_src).unwrap();
        let files = [file];
        let mut exec = ExecContext::from_files(&files, 100_000);

        // 1. Empty slice
        let mut p_empty = StackPoolRuntime::new(layout_of_slice("i64", 0).unwrap());
        let res_empty = exec
            .call_fn(
                "math::prefix::prefix_sums",
                vec![Val::Slice(vec![])],
                Some(&mut p_empty),
            )
            .unwrap();
        assert_eq!(res_empty, Val::Slice(vec![]));
        assert_eq!(p_empty.remaining(), 0);

        // 2. Exact byte fit for [10, 20, -5, 7]
        let input = Val::Slice(vec![Val::Int(10), Val::Int(20), Val::Int(-5), Val::Int(7)]);
        let needed = layout_of_slice("i64", 4).unwrap();
        let mut p_exact = StackPoolRuntime::new(needed);
        let res_ok = exec
            .call_fn(
                "math::prefix::try_prefix_sums",
                vec![input.clone()],
                Some(&mut p_exact),
            )
            .unwrap();
        assert_eq!(
            res_ok,
            Val::Result(Ok(Box::new(Val::Slice(vec![
                Val::Int(10),
                Val::Int(30),
                Val::Int(25),
                Val::Int(32),
            ]))))
        );
        assert_eq!(p_exact.remaining(), 0);

        // 3. Pool 1 byte short -> returns Err(PoolFull) with cursor completely unchanged!
        let mut p_short = StackPoolRuntime::new(needed - 1);
        let res_err = exec
            .call_fn(
                "math::prefix::try_prefix_sums",
                vec![input],
                Some(&mut p_short),
            )
            .unwrap();
        assert_eq!(res_err, Val::Result(Err(Box::new(Val::PoolFull))));
        assert_eq!(p_short.remaining(), needed - 1);
    }
}
