//! Pure-Rust Deterministic MIR Reference Interpreter (`trout-mir::interp`, zero `unsafe`).
//!
//! Serves as the canonical reference oracle for 3-way differential testing across
//! `trout-mir::interp` == `trout-cranelift` == `trout-llvm` (`-O3`) on arbitrary
//! general MIR modules (structs, enums, `match`, `?`, loops, recursion, `f64`, and generics).

use crate::{MirBinOp, MirCmp, MirFn, MirModule, MirOperand, MirStmt, MirTerminator, MirType};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterpOutput {
    pub ret_i64: i64,
    pub ret_f64_bits: u64,
    pub stdout: Vec<String>,
    pub steps: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterpError {
    pub message: String,
}

impl std::fmt::Display for InterpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MIR interpreter error: {}", self.message)
    }
}

impl std::error::Error for InterpError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MVal {
    I64(i64),
    F64(u64),
    Ptr(usize), // index into stack memory arena
    Unit,
}

impl MVal {
    fn as_i64(self) -> Result<i64, InterpError> {
        match self {
            Self::I64(v) => Ok(v),
            other => Err(ierr(format!("expected i64, found {other:?}"))),
        }
    }

    fn as_f64(self) -> Result<f64, InterpError> {
        match self {
            Self::F64(bits) => Ok(f64::from_bits(bits)),
            other => Err(ierr(format!("expected f64, found {other:?}"))),
        }
    }

    fn as_ptr(self) -> Result<usize, InterpError> {
        match self {
            Self::Ptr(p) => Ok(p),
            other => Err(ierr(format!("expected ptr, found {other:?}"))),
        }
    }
}

struct Machine<'a> {
    fns: BTreeMap<String, &'a MirFn>,
    mem: Vec<Vec<MVal>>,
    pool_slice_overhead: u64,
    stdout: Vec<String>,
    steps: usize,
    max_steps: usize,
}

/// Executes `trout_main` in `mir` and returns its exit value and captured stdout lines.
pub fn run_mir_main(mir: &MirModule, max_steps: usize) -> Result<InterpOutput, InterpError> {
    run_mir_fn(mir, "trout_main", &[], max_steps)
}

/// Executes any exported scalar-returning function in `mir` by `export_name`.
pub fn run_mir_fn(
    mir: &MirModule,
    export_name: &str,
    args: &[i64],
    max_steps: usize,
) -> Result<InterpOutput, InterpError> {
    let mut fns = BTreeMap::new();
    for f in &mir.functions {
        fns.insert(f.export_name.clone(), f);
    }
    let mut m = Machine {
        fns,
        mem: Vec::new(),
        pool_slice_overhead: mir.pool_slice_overhead,
        stdout: Vec::new(),
        steps: 0,
        max_steps,
    };
    let margs: Vec<MVal> = args.iter().copied().map(MVal::I64).collect();
    let ret = m.exec_fn(export_name, &margs)?;
    let (ret_i64, ret_f64_bits) = match ret {
        MVal::I64(v) => (v, 0),
        MVal::F64(b) => (0, b),
        MVal::Unit | MVal::Ptr(_) => (0, 0),
    };
    Ok(InterpOutput {
        ret_i64,
        ret_f64_bits,
        stdout: m.stdout,
        steps: m.steps,
    })
}

/// Initializes a stackless compiled `FutureFrame` buffer (`frame: &mut [i64]`) via MIR `init`.
pub fn run_mir_frame_init(
    mir: &MirModule,
    init_export: &str,
    frame: &mut [i64],
    scalar_args: &[i64],
    max_steps: usize,
) -> Result<(), InterpError> {
    let mut fns = BTreeMap::new();
    for f in &mir.functions {
        fns.insert(f.export_name.clone(), f);
    }
    let mut m = Machine {
        fns,
        mem: vec![frame.iter().copied().map(MVal::I64).collect()],
        pool_slice_overhead: mir.pool_slice_overhead,
        stdout: Vec::new(),
        steps: 0,
        max_steps,
    };
    let mut margs = Vec::with_capacity(1 + scalar_args.len());
    margs.push(MVal::Ptr(0));
    for &v in scalar_args {
        margs.push(MVal::I64(v));
    }
    let _ = m.exec_fn(init_export, &margs)?;
    for (dst, src) in frame.iter_mut().zip(m.mem[0].iter()) {
        *dst = src.as_i64()?;
    }
    Ok(())
}

/// Polls a stackless compiled `FutureFrame` buffer (`frame`, `out_poll`) via MIR `poll`.
pub fn run_mir_frame_poll(
    mir: &MirModule,
    poll_export: &str,
    frame: &mut [i64],
    scalar_args: &[i64],
    out_poll: &mut [i64],
    max_steps: usize,
) -> Result<(), InterpError> {
    let mut fns = BTreeMap::new();
    for f in &mir.functions {
        fns.insert(f.export_name.clone(), f);
    }
    let mut m = Machine {
        fns,
        mem: vec![
            frame.iter().copied().map(MVal::I64).collect(),
            out_poll.iter().copied().map(MVal::I64).collect(),
        ],
        pool_slice_overhead: mir.pool_slice_overhead,
        stdout: Vec::new(),
        steps: 0,
        max_steps,
    };
    let mut margs = Vec::with_capacity(2 + scalar_args.len());
    margs.push(MVal::Ptr(0));
    for &v in scalar_args {
        margs.push(MVal::I64(v));
    }
    margs.push(MVal::Ptr(1));
    let _ = m.exec_fn(poll_export, &margs)?;
    for (dst, src) in frame.iter_mut().zip(m.mem[0].iter()) {
        *dst = src.as_i64()?;
    }
    for (dst, src) in out_poll.iter_mut().zip(m.mem[1].iter()) {
        *dst = src.as_i64()?;
    }
    Ok(())
}

impl<'a> Machine<'a> {
    fn exec_fn(&mut self, export_name: &str, args: &[MVal]) -> Result<MVal, InterpError> {
        let mfn = *self
            .fns
            .get(export_name)
            .ok_or_else(|| ierr(format!("unknown MIR function `{export_name}`")))?;
        if args.len() != mfn.params.len() {
            return Err(ierr(format!(
                "`{export_name}` expected {} args, got {}",
                mfn.params.len(),
                args.len()
            )));
        }

        let mut env: BTreeMap<String, MVal> = BTreeMap::new();
        for (p, &v) in mfn.params.iter().zip(args.iter()) {
            env.insert(p.name.clone(), v);
        }
        for (lname, lty) in &mfn.locals {
            let init = match lty {
                MirType::F64 => MVal::F64(0),
                MirType::I64 | MirType::Bool => MVal::I64(0),
                MirType::Unit => MVal::Unit,
                _ => MVal::Ptr(usize::MAX),
            };
            env.insert(lname.clone(), init);
        }

        let mut block_idx: BTreeMap<&str, usize> = BTreeMap::new();
        for (i, b) in mfn.blocks.iter().enumerate() {
            block_idx.insert(b.label.as_str(), i);
        }

        let mut cur = 0usize;
        loop {
            let blk = &mfn.blocks[cur];
            for stmt in &blk.stmts {
                self.steps += 1;
                if self.steps > self.max_steps {
                    return Err(ierr("MIR interpreter step limit exceeded"));
                }
                match stmt {
                    MirStmt::ProvenAssume { .. } => {}
                    MirStmt::Assign { dst, val } => {
                        let v = eval_op(val, &env)?;
                        env.insert(dst.clone(), v);
                    }
                    MirStmt::BinOp {
                        dst, op, lhs, rhs, ..
                    } => {
                        let l = eval_op(lhs, &env)?.as_i64()?;
                        let r = eval_op(rhs, &env)?.as_i64()?;
                        let res = match op {
                            MirBinOp::Add => l.wrapping_add(r),
                            MirBinOp::Sub => l.wrapping_sub(r),
                            MirBinOp::Mul => l.wrapping_mul(r),
                            MirBinOp::Div => {
                                if r == 0 {
                                    return Err(ierr("division by zero"));
                                }
                                l.wrapping_div(r)
                            }
                            MirBinOp::Rem => {
                                if r == 0 {
                                    return Err(ierr("remainder by zero"));
                                }
                                l.wrapping_rem(r)
                            }
                            MirBinOp::Shl => l.wrapping_shl(r as u32),
                            MirBinOp::Shr => l.wrapping_shr(r as u32),
                            MirBinOp::BitAnd => l & r,
                            MirBinOp::BitOr => l | r,
                            MirBinOp::BitXor => l ^ r,
                        };
                        env.insert(dst.clone(), MVal::I64(res));
                    }
                    MirStmt::FBinOp { dst, op, lhs, rhs } => {
                        let l = eval_op(lhs, &env)?.as_f64()?;
                        let r = eval_op(rhs, &env)?.as_f64()?;
                        let res = match op {
                            MirBinOp::Add => l + r,
                            MirBinOp::Sub => l - r,
                            MirBinOp::Mul => l * r,
                            MirBinOp::Div => l / r,
                            _ => return Err(ierr(format!("unsupported f64 op `{op:?}`"))),
                        };
                        env.insert(dst.clone(), MVal::F64(res.to_bits()));
                    }
                    MirStmt::IntToF64 { dst, val } => {
                        let i = eval_op(val, &env)?.as_i64()?;
                        env.insert(dst.clone(), MVal::F64((i as f64).to_bits()));
                    }
                    MirStmt::F64ToInt { dst, val } => {
                        let f = eval_op(val, &env)?.as_f64()?;
                        env.insert(dst.clone(), MVal::I64(f as i64));
                    }
                    MirStmt::BitcastF64ToI64 { dst, val } => {
                        let f = eval_op(val, &env)?.as_f64()?;
                        env.insert(dst.clone(), MVal::I64(f.to_bits() as i64));
                    }
                    MirStmt::BitcastI64ToF64 { dst, val } => {
                        let i = eval_op(val, &env)?.as_i64()?;
                        env.insert(dst.clone(), MVal::F64(i as u64));
                    }
                    MirStmt::Cmp { dst, lhs, cmp, rhs } => {
                        let l = eval_op(lhs, &env)?.as_i64()?;
                        let r = eval_op(rhs, &env)?.as_i64()?;
                        let b = eval_icomp(*cmp, l, r);
                        env.insert(dst.clone(), MVal::I64(if b { 1 } else { 0 }));
                    }
                    MirStmt::FCmp { dst, lhs, cmp, rhs } => {
                        let l = eval_op(lhs, &env)?.as_f64()?;
                        let r = eval_op(rhs, &env)?.as_f64()?;
                        let b = match cmp {
                            MirCmp::Eq => l == r,
                            MirCmp::Ne => l != r,
                            MirCmp::Lt => l < r,
                            MirCmp::Le => l <= r,
                            MirCmp::Gt => l > r,
                            MirCmp::Ge => l >= r,
                        };
                        env.insert(dst.clone(), MVal::I64(if b { 1 } else { 0 }));
                    }
                    MirStmt::StackAllocWords { dst, words } => {
                        let id = self.mem.len();
                        self.mem.push(vec![MVal::I64(0); (*words).max(1) as usize]);
                        env.insert(dst.clone(), MVal::Ptr(id));
                    }
                    MirStmt::PoolInit {
                        pool_dst,
                        buf_words,
                        cap_bytes,
                    } => {
                        let arena_id = self.mem.len();
                        self.mem
                            .push(vec![MVal::I64(0); (*buf_words).max(1) as usize]);
                        let hdr_id = self.mem.len();
                        self.mem.push(vec![
                            MVal::Ptr(arena_id),
                            MVal::I64(*cap_bytes as i64),
                            MVal::I64(0),
                        ]);
                        env.insert(pool_dst.clone(), MVal::Ptr(hdr_id));
                    }
                    MirStmt::LayoutOfI64 { dst, len } => {
                        let n = eval_op(len, &env)?.as_i64()?;
                        let total = n.saturating_mul(8) + 7 + self.pool_slice_overhead as i64;
                        env.insert(dst.clone(), MVal::I64(total));
                    }
                    MirStmt::PoolRemaining { dst, pool } => {
                        let pid = env
                            .get(pool)
                            .copied()
                            .ok_or_else(|| ierr(format!("unknown pool `{pool}`")))?
                            .as_ptr()?;
                        let cap = self.mem[pid][1].as_i64()?;
                        let used = self.mem[pid][2].as_i64()?;
                        env.insert(dst.clone(), MVal::I64(cap - used));
                    }
                    MirStmt::PoolAllocI64 {
                        pool,
                        len,
                        dst_ok,
                        dst_ptr,
                        ..
                    }
                    | MirStmt::PoolAllocF64 {
                        pool,
                        len,
                        dst_ok,
                        dst_ptr,
                        ..
                    } => {
                        let pid = env
                            .get(pool)
                            .copied()
                            .ok_or_else(|| ierr(format!("unknown pool `{pool}`")))?
                            .as_ptr()?;
                        let n = eval_op(len, &env)?.as_i64()?;
                        let needed = n.saturating_mul(8) + 7 + self.pool_slice_overhead as i64;
                        let cap = self.mem[pid][1].as_i64()?;
                        let used = self.mem[pid][2].as_i64()?;
                        if n >= 0 && cap - used >= needed {
                            self.mem[pid][2] = MVal::I64(used + needed);
                            let slice_id = self.mem.len();
                            let init_val = if matches!(stmt, MirStmt::PoolAllocF64 { .. }) {
                                MVal::F64(0)
                            } else {
                                MVal::I64(0)
                            };
                            self.mem.push(vec![init_val; (n as usize).max(1)]);
                            env.insert(dst_ok.clone(), MVal::I64(1));
                            env.insert(dst_ptr.clone(), MVal::Ptr(slice_id));
                        } else {
                            env.insert(dst_ok.clone(), MVal::I64(0));
                            env.insert(dst_ptr.clone(), MVal::Ptr(usize::MAX));
                        }
                    }
                    MirStmt::LoadPtr { dst, base, idx } => {
                        let ptr = env
                            .get(base)
                            .copied()
                            .ok_or_else(|| ierr(format!("unknown ptr `{base}`")))?
                            .as_ptr()?;
                        let i = eval_op(idx, &env)?.as_i64()? as usize;
                        let v = *self
                            .mem
                            .get(ptr)
                            .and_then(|s| s.get(i))
                            .ok_or_else(|| ierr(format!("OOB LoadPtr `{base}[{i}]`")))?;
                        env.insert(dst.clone(), v);
                    }
                    MirStmt::StorePtr { base, idx, val } => {
                        let ptr = env
                            .get(base)
                            .copied()
                            .ok_or_else(|| ierr(format!("unknown ptr `{base}`")))?
                            .as_ptr()?;
                        let i = eval_op(idx, &env)?.as_i64()? as usize;
                        let v = eval_op(val, &env)?;
                        let slot = self
                            .mem
                            .get_mut(ptr)
                            .and_then(|s| s.get_mut(i))
                            .ok_or_else(|| ierr(format!("OOB StorePtr `{base}[{i}]`")))?;
                        *slot = v;
                    }
                    MirStmt::LoadI64 { dst, base, idx, .. } => {
                        let ptr = env
                            .get(base)
                            .copied()
                            .ok_or_else(|| ierr(format!("unknown ptr `{base}`")))?
                            .as_ptr()?;
                        let i = eval_op(idx, &env)?.as_i64()? as usize;
                        let v = *self
                            .mem
                            .get(ptr)
                            .and_then(|s| s.get(i))
                            .ok_or_else(|| ierr(format!("OOB LoadI64 `{base}[{i}]`")))?;
                        env.insert(dst.clone(), v);
                    }
                    MirStmt::StoreI64 { base, idx, val, .. } => {
                        let ptr = env
                            .get(base)
                            .copied()
                            .ok_or_else(|| ierr(format!("unknown ptr `{base}`")))?
                            .as_ptr()?;
                        let i = eval_op(idx, &env)?.as_i64()? as usize;
                        let v = eval_op(val, &env)?;
                        let slot = self
                            .mem
                            .get_mut(ptr)
                            .and_then(|s| s.get_mut(i))
                            .ok_or_else(|| ierr(format!("OOB StoreI64 `{base}[{i}]`")))?;
                        *slot = v;
                    }
                    MirStmt::LoadF64 { dst, base, idx, .. } => {
                        let ptr = env
                            .get(base)
                            .copied()
                            .ok_or_else(|| ierr(format!("unknown ptr `{base}`")))?
                            .as_ptr()?;
                        let i = eval_op(idx, &env)?.as_i64()? as usize;
                        let v = *self
                            .mem
                            .get(ptr)
                            .and_then(|s| s.get(i))
                            .ok_or_else(|| ierr(format!("OOB LoadF64 `{base}[{i}]`")))?;
                        let fval = match v {
                            MVal::F64(b) => MVal::F64(b),
                            MVal::I64(b) => MVal::F64(b as u64),
                            other => {
                                return Err(ierr(format!("expected f64 slot, found {other:?}")));
                            }
                        };
                        env.insert(dst.clone(), fval);
                    }
                    MirStmt::StoreF64 { base, idx, val, .. } => {
                        let ptr = env
                            .get(base)
                            .copied()
                            .ok_or_else(|| ierr(format!("unknown ptr `{base}`")))?
                            .as_ptr()?;
                        let i = eval_op(idx, &env)?.as_i64()? as usize;
                        let v = eval_op(val, &env)?;
                        let slot = self
                            .mem
                            .get_mut(ptr)
                            .and_then(|s| s.get_mut(i))
                            .ok_or_else(|| ierr(format!("OOB StoreF64 `{base}[{i}]`")))?;
                        *slot = v;
                    }
                    MirStmt::Call { dst, callee, args } => {
                        let mut cargs = Vec::with_capacity(args.len());
                        for (a, _) in args {
                            cargs.push(eval_op(a, &env)?);
                        }
                        let rv = self.exec_fn(callee, &cargs)?;
                        if let Some(d) = dst {
                            env.insert(d.clone(), rv);
                        }
                    }
                    MirStmt::PrintI64 { val } => {
                        let v = eval_op(val, &env)?.as_i64()?;
                        self.stdout.push(v.to_string());
                    }
                    MirStmt::PrintF64 { val } => {
                        let v = eval_op(val, &env)?.as_f64()?;
                        // Matches C `printf("%.6g\n", v)` formatting used by native runtime shim!
                        self.stdout.push(format_f64_compat(v));
                    }
                    MirStmt::PrintStr { text } => {
                        self.stdout.push(text.clone());
                    }
                    MirStmt::PrintBytes { ptr, len } => {
                        let pid = eval_op(ptr, &env)?.as_ptr()?;
                        let n = eval_op(len, &env)?.as_i64()?.max(0) as usize;
                        let mut bytes = Vec::with_capacity(n);
                        for i in 0..n {
                            let b = self
                                .mem
                                .get(pid)
                                .and_then(|s| s.get(i))
                                .ok_or_else(|| ierr(format!("OOB PrintBytes[{i}]")))?
                                .as_i64()?;
                            bytes.push((b & 0xFF) as u8);
                        }
                        self.stdout
                            .push(String::from_utf8_lossy(&bytes).into_owned());
                    }
                    MirStmt::Trap { code } => {
                        return Err(ierr(format!("trout_rt_trap({code})")));
                    }
                    _ => {
                        return Err(ierr(format!(
                            "MIR interpreter does not execute slice-pool stmt `{stmt:?}`"
                        )));
                    }
                }
            }

            match &blk.term {
                MirTerminator::Jump(lbl) => {
                    cur = *block_idx
                        .get(lbl.as_str())
                        .ok_or_else(|| ierr(format!("unknown block `{lbl}`")))?;
                }
                MirTerminator::BranchCmp {
                    lhs,
                    cmp,
                    rhs,
                    then_bb,
                    else_bb,
                } => {
                    let l = eval_op(lhs, &env)?.as_i64()?;
                    let r = eval_op(rhs, &env)?.as_i64()?;
                    let target = if eval_icomp(*cmp, l, r) {
                        then_bb
                    } else {
                        else_bb
                    };
                    cur = *block_idx
                        .get(target.as_str())
                        .ok_or_else(|| ierr(format!("unknown block `{target}`")))?;
                }
                MirTerminator::Return => return Ok(MVal::Unit),
                MirTerminator::ReturnVal(op) => return eval_op(op, &env),
            }
        }
    }
}

fn format_f64_compat(v: f64) -> String {
    if v == 0.0 {
        return "0".to_string();
    }
    if v.fract() == 0.0 && v.abs() < 1e6 {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

fn eval_op(op: &MirOperand, env: &BTreeMap<String, MVal>) -> Result<MVal, InterpError> {
    match op {
        MirOperand::ConstI64(n) => Ok(MVal::I64(*n)),
        MirOperand::ConstF64(b) => Ok(MVal::F64(*b)),
        MirOperand::Local(name) => env
            .get(name)
            .copied()
            .ok_or_else(|| ierr(format!("unknown MIR local `{name}`"))),
    }
}

fn eval_icomp(cmp: MirCmp, l: i64, r: i64) -> bool {
    match cmp {
        MirCmp::Eq => l == r,
        MirCmp::Ne => l != r,
        MirCmp::Lt => l < r,
        MirCmp::Le => l <= r,
        MirCmp::Gt => l > r,
        MirCmp::Ge => l >= r,
    }
}

fn ierr(message: impl Into<String>) -> InterpError {
    InterpError {
        message: message.into(),
    }
}
