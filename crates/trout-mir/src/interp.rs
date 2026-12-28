//! Pure-Rust Deterministic MIR Reference Interpreter (`trout-mir::interp`, zero `unsafe`).
//!
//! Serves as the canonical reference oracle for 3-way differential testing across
//! `trout-mir::interp` == `trout-cranelift` == `trout-llvm` (`-O3`) on arbitrary
//! general MIR modules (structs, enums, `match`, `?`, loops, recursion, `f64`, and generics).

mod memory;
mod threads;
mod vectored;
use memory::VirtualMemory;

use crate::{
    MirBinOp, MirBitUnOp, MirCmp, MirFn, MirModule, MirOperand, MirStmt, MirTerminator, MirType,
};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterpOutput {
    pub ret_i64: i64,
    pub ret_f64_bits: u64,
    pub stdout: Vec<String>,
    pub stdout_bytes: Vec<u8>,
    pub stderr_bytes: Vec<u8>,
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
    F32(u32),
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

    fn as_f32(self) -> Result<f32, InterpError> {
        match self {
            Self::F32(bits) => Ok(f32::from_bits(bits)),
            other => Err(ierr(format!("expected f32, found {other:?}"))),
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
            Self::I64(0) => Ok(usize::MAX),
            other => Err(ierr(format!("expected ptr, found {other:?}"))),
        }
    }
}

struct Machine<'a> {
    files: trout_runtime::standard_io::FileTable,
    fns: BTreeMap<String, &'a MirFn>,
    mem: Vec<Vec<MVal>>,
    bytes: BTreeMap<usize, Vec<u8>>,
    mapped_files: BTreeMap<usize, i64>,
    virtuals: BTreeMap<usize, VirtualMemory>,
    views: BTreeMap<usize, (usize, usize)>,
    pool_slice_overhead: u64,
    stdout: Vec<Vec<u8>>,
    stdout_bytes: Vec<u8>,
    stderr_bytes: Vec<u8>,
    steps: usize,
    max_steps: usize,
}

impl<'a> Machine<'a> {
    fn new(
        files: trout_runtime::standard_io::FileTable,
        fns: BTreeMap<String, &'a MirFn>,
        pool_slice_overhead: u64,
        max_steps: usize,
    ) -> Self {
        Self {
            files,
            fns,
            mem: Vec::new(),
            bytes: BTreeMap::new(),
            mapped_files: BTreeMap::new(),
            virtuals: BTreeMap::new(),
            views: BTreeMap::new(),
            pool_slice_overhead,
            stdout: Vec::new(),
            stdout_bytes: Vec::new(),
            stderr_bytes: Vec::new(),
            steps: 0,
            max_steps,
        }
    }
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
    run_mir_fn_with_files(
        mir,
        export_name,
        args,
        max_steps,
        &mut trout_runtime::standard_io::FileTable::simulated(),
    )
}
/// Execute with an explicitly supplied filesystem. Standard output/error are captured as bytes.
pub fn run_mir_fn_with_files(
    mir: &MirModule,
    export_name: &str,
    args: &[i64],
    max_steps: usize,
    files: &mut trout_runtime::standard_io::FileTable,
) -> Result<InterpOutput, InterpError> {
    let mut fns = BTreeMap::new();
    for f in &mir.functions {
        fns.insert(f.export_name.clone(), f);
    }
    let mut m = Machine::new(
        std::mem::take(files),
        fns,
        mir.pool_slice_overhead,
        max_steps,
    );
    let margs: Vec<MVal> = args.iter().copied().map(MVal::I64).collect();
    let ret = m.exec_fn(export_name, &margs);
    *files = m.files;
    let ret = ret?;
    let (ret_i64, ret_f64_bits) = match ret {
        MVal::I64(v) => (v, 0),
        MVal::F32(b) => (0, u64::from(b)),
        MVal::F64(b) => (0, b),
        MVal::Unit | MVal::Ptr(_) => (0, 0),
    };
    Ok(InterpOutput {
        ret_i64,
        ret_f64_bits,
        stdout: m
            .stdout
            .iter()
            .map(|line| String::from_utf8_lossy(line).into_owned())
            .collect(),
        stdout_bytes: m.stdout_bytes,
        stderr_bytes: m.stderr_bytes,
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
        files: Default::default(),
        fns,
        mem: vec![frame.iter().copied().map(MVal::I64).collect()],
        bytes: BTreeMap::new(),
        mapped_files: BTreeMap::new(),
        virtuals: BTreeMap::new(),
        views: BTreeMap::new(),
        pool_slice_overhead: mir.pool_slice_overhead,
        stdout: Vec::new(),
        stdout_bytes: Vec::new(),
        stderr_bytes: Vec::new(),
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
        files: Default::default(),
        fns,
        mem: vec![
            frame.iter().copied().map(MVal::I64).collect(),
            out_poll.iter().copied().map(MVal::I64).collect(),
        ],
        bytes: BTreeMap::new(),
        mapped_files: BTreeMap::new(),
        virtuals: BTreeMap::new(),
        views: BTreeMap::new(),
        pool_slice_overhead: mir.pool_slice_overhead,
        stdout: Vec::new(),
        stdout_bytes: Vec::new(),
        stderr_bytes: Vec::new(),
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
    fn line(&mut self, bytes: Vec<u8>) {
        self.stdout_bytes.extend_from_slice(&bytes);
        self.stdout_bytes.push(b'\n');
        self.stdout.push(bytes);
    }
    fn exec_fn(&mut self, export_name: &str, args: &[MVal]) -> Result<MVal, InterpError> {
        if let ("trout_rt_float", [op, a, b, c]) = (export_name, args) {
            return Ok(MVal::F64(
                trout_runtime::standard::float(op.as_i64()?, a.as_f64()?, b.as_f64()?, c.as_f64()?)
                    .to_bits(),
            ));
        }
        if let Some(value) = self.memory_call(export_name, args)? {
            return Ok(value);
        }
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
                MirType::F32 => MVal::F32(0),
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
                            MirBinOp::UDiv => (l as u64)
                                .checked_div(r as u64)
                                .ok_or_else(|| ierr("division by zero"))?
                                as i64,
                            MirBinOp::URem => (l as u64)
                                .checked_rem(r as u64)
                                .ok_or_else(|| ierr("remainder by zero"))?
                                as i64,
                            MirBinOp::UShr => (l as u64).wrapping_shr(r as u32) as i64,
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
                            MirBinOp::Rotl => (l as u64).rotate_left(r as u32) as i64,
                            MirBinOp::Rotr => (l as u64).rotate_right(r as u32) as i64,
                        };
                        env.insert(dst.clone(), MVal::I64(res));
                    }
                    MirStmt::BitUnOp { dst, op, val } => {
                        let v = eval_op(val, &env)?.as_i64()? as u64;
                        let res = match op {
                            MirBitUnOp::Clz => i64::from(v.leading_zeros()),
                            MirBitUnOp::Ctz => i64::from(v.trailing_zeros()),
                            MirBitUnOp::Popcnt => i64::from(v.count_ones()),
                            MirBitUnOp::Bswap => v.swap_bytes() as i64,
                        };
                        env.insert(dst.clone(), MVal::I64(res));
                    }
                    MirStmt::F32BinOp { dst, op, lhs, rhs } => {
                        let l = eval_op(lhs, &env)?.as_f32()?;
                        let r = eval_op(rhs, &env)?.as_f32()?;
                        let res = match op {
                            MirBinOp::Add => l + r,
                            MirBinOp::Sub => l - r,
                            MirBinOp::Mul => l * r,
                            MirBinOp::Div => l / r,
                            _ => return Err(ierr(format!("unsupported f32 op `{op:?}`"))),
                        };
                        env.insert(dst.clone(), MVal::F32(res.to_bits()));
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
                    MirStmt::IntToF32 { dst, val } => {
                        let i = eval_op(val, &env)?.as_i64()?;
                        env.insert(dst.clone(), MVal::F32((i as f32).to_bits()));
                    }
                    MirStmt::UIntToF32 { dst, val } => {
                        let i = eval_op(val, &env)?.as_i64()? as u64;
                        env.insert(dst.clone(), MVal::F32((i as f32).to_bits()));
                    }
                    MirStmt::F32ToInt { dst, val } => {
                        let f = eval_op(val, &env)?.as_f32()?;
                        env.insert(dst.clone(), MVal::I64(f as i64));
                    }
                    MirStmt::F32ToUInt { dst, val } => {
                        let f = eval_op(val, &env)?.as_f32()?;
                        env.insert(dst.clone(), MVal::I64((f as u64) as i64));
                    }
                    MirStmt::IntToF64 { dst, val } => {
                        let i = eval_op(val, &env)?.as_i64()?;
                        env.insert(dst.clone(), MVal::F64((i as f64).to_bits()));
                    }
                    MirStmt::UIntToF64 { dst, val } => {
                        let i = eval_op(val, &env)?.as_i64()? as u64;
                        env.insert(dst.clone(), MVal::F64((i as f64).to_bits()));
                    }
                    MirStmt::F64ToInt { dst, val } => {
                        let f = eval_op(val, &env)?.as_f64()?;
                        env.insert(dst.clone(), MVal::I64(f as i64));
                    }
                    MirStmt::F64ToUInt { dst, val } => {
                        let f = eval_op(val, &env)?.as_f64()?;
                        env.insert(dst.clone(), MVal::I64((f as u64) as i64));
                    }
                    MirStmt::F32ToF64 { dst, val } => {
                        let f = eval_op(val, &env)?.as_f32()?;
                        env.insert(dst.clone(), MVal::F64(f64::from(f).to_bits()));
                    }
                    MirStmt::F64ToF32 { dst, val } => {
                        let f = eval_op(val, &env)?.as_f64()?;
                        env.insert(dst.clone(), MVal::F32((f as f32).to_bits()));
                    }
                    MirStmt::BitcastF32ToI64 { dst, val } => {
                        let f = eval_op(val, &env)?.as_f32()?;
                        env.insert(dst.clone(), MVal::I64(i64::from(f.to_bits())));
                    }
                    MirStmt::BitcastI64ToF32 { dst, val } => {
                        let i = eval_op(val, &env)?.as_i64()?;
                        env.insert(dst.clone(), MVal::F32(i as u32));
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
                    MirStmt::F32Cmp { dst, lhs, cmp, rhs } => {
                        let l = eval_op(lhs, &env)?.as_f32()?;
                        let r = eval_op(rhs, &env)?.as_f32()?;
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
                        let total = n
                            .wrapping_mul(8)
                            .wrapping_add(7 + self.pool_slice_overhead as i64);
                        env.insert(dst.clone(), MVal::I64(total));
                    }
                    MirStmt::PoolRemaining { dst, pool } => {
                        let pid = env
                            .get(pool)
                            .copied()
                            .ok_or_else(|| ierr(format!("unknown pool `{pool}`")))?
                            .as_ptr()?;
                        let (root, hdr) = self.word_address(pid, 0)?;
                        let cap = self.read_word(root, hdr + 1)?.as_i64()?;
                        let used = self.read_word(root, hdr + 2)?.as_i64()?;
                        env.insert(dst.clone(), MVal::I64(cap - used));
                    }
                    MirStmt::PoolAllocU8 {
                        pool,
                        len,
                        dst_ok,
                        dst_ptr,
                        ..
                    }
                    | MirStmt::PoolAllocI32 {
                        pool,
                        len,
                        dst_ok,
                        dst_ptr,
                        ..
                    }
                    | MirStmt::PoolAllocI64 {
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
                        let stride = match stmt {
                            MirStmt::PoolAllocU8 { .. } => 1,
                            MirStmt::PoolAllocI32 { .. } => 4,
                            _ => 8,
                        };
                        let needed = n.checked_mul(stride).and_then(|size| {
                            size.checked_add(stride - 1 + self.pool_slice_overhead as i64)
                        });
                        let (root, hdr) = self.word_address(pid, 0)?;
                        let cap = self.read_word(root, hdr + 1)?.as_i64()?;
                        let used = self.read_word(root, hdr + 2)?.as_i64()?;
                        if let Some(needed) = needed.filter(|size| n >= 0 && cap - used >= *size) {
                            self.write_word(root, hdr + 2, MVal::I64(used + needed))?;
                            let base = self.read_word(root, hdr)?.as_ptr()?;
                            let (root, start) = self.views.get(&base).copied().unwrap_or((base, 0));
                            let offset = (start + used as usize).next_multiple_of(stride as usize);
                            let slice_id = self.new_view(root, offset);
                            env.insert(dst_ok.clone(), MVal::I64(1));
                            env.insert(dst_ptr.clone(), MVal::Ptr(slice_id));
                        } else {
                            env.insert(dst_ok.clone(), MVal::I64(0));
                            env.insert(dst_ptr.clone(), MVal::Ptr(usize::MAX));
                        }
                    }
                    MirStmt::PtrNonNull { dst, ptr } => {
                        let p = eval_op(ptr, &env)?.as_ptr()?;
                        env.insert(dst.clone(), MVal::I64((p != usize::MAX).into()));
                    }
                    MirStmt::PtrOffset { dst, base, bytes } => {
                        let p = env[base].as_ptr()?;
                        let (root, start) = self.views.get(&p).copied().unwrap_or((p, 0));
                        let off = eval_op(bytes, &env)?.as_i64()? as usize;
                        let id = self.new_view(
                            root,
                            start
                                .checked_add(off)
                                .ok_or_else(|| ierr("address overflow"))?,
                        );
                        env.insert(dst.clone(), MVal::Ptr(id));
                    }
                    MirStmt::ByteLiteral { dst, text } => {
                        let id = self.mem.len();
                        self.mem.push(Vec::new());
                        self.bytes.insert(id, text.as_bytes().to_vec());
                        env.insert(dst.clone(), MVal::Ptr(id));
                    }
                    MirStmt::LoadU8 { dst, base, idx } => {
                        let id = env[base].as_ptr()?;
                        let i = eval_op(idx, &env)?.as_i64()? as usize;
                        let byte = self.byte_at(id, i)?;
                        env.insert(dst.clone(), MVal::I64(i64::from(byte)));
                    }
                    MirStmt::LoadI32 {
                        dst,
                        base,
                        idx,
                        signed,
                    } => {
                        let id = env[base].as_ptr()?;
                        let i = eval_op(idx, &env)?.as_i64()? as usize;
                        let mut raw = [0u8; 4];
                        for (k, slot) in raw.iter_mut().enumerate() {
                            *slot = self.byte_at(id, i * 4 + k)?;
                        }
                        let v = if *signed {
                            i64::from(i32::from_le_bytes(raw))
                        } else {
                            i64::from(u32::from_le_bytes(raw))
                        };
                        env.insert(dst.clone(), MVal::I64(v));
                    }
                    MirStmt::StoreI32 { base, idx, val } => {
                        let id = env[base].as_ptr()?;
                        let i = eval_op(idx, &env)?.as_i64()? as usize;
                        let v = eval_op(val, &env)?.as_i64()? as u32;
                        for (k, byte) in v.to_le_bytes().into_iter().enumerate() {
                            self.store_byte(id, i * 4 + k, byte)?;
                        }
                    }
                    MirStmt::StoreU8 { base, idx, val } => {
                        let id = env[base].as_ptr()?;
                        let i = eval_op(idx, &env)?.as_i64()? as usize;
                        let v = eval_op(val, &env)?.as_i64()? as u8;
                        self.store_byte(id, i, v)?;
                    }
                    MirStmt::LoadPtr { dst, base, idx }
                    | MirStmt::LoadI64 { dst, base, idx, .. }
                    | MirStmt::LoadF64 { dst, base, idx, .. } => {
                        let (root, word) =
                            self.word_address(env[base].as_ptr()?, eval_op(idx, &env)?.as_i64()?)?;
                        let value = match (self.read_word(root, word)?, stmt) {
                            (MVal::I64(bits), MirStmt::LoadF64 { .. }) => MVal::F64(bits as u64),
                            (value, _) => value,
                        };
                        env.insert(dst.clone(), value);
                    }
                    MirStmt::StorePtr { base, idx, val }
                    | MirStmt::StoreI64 { base, idx, val, .. }
                    | MirStmt::StoreF64 { base, idx, val, .. } => {
                        let (root, word) =
                            self.word_address(env[base].as_ptr()?, eval_op(idx, &env)?.as_i64()?)?;
                        self.write_word(root, word, eval_op(val, &env)?)?;
                    }
                    MirStmt::ThreadPair {
                        dst,
                        workers,
                        frames,
                        words,
                    } => {
                        let ids = [env[&frames[0]].as_ptr()?, env[&frames[1]].as_ptr()?];
                        let status = self.thread_pair(workers, ids, *words)?;
                        env.insert(dst.clone(), MVal::I64(status));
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
                        self.line(v.to_string().into_bytes());
                    }
                    MirStmt::PrintF64 { val } => {
                        let v = eval_op(val, &env)?.as_f64()?;
                        // Matches C `printf("%.6g\n", v)` formatting used by native runtime shim!
                        self.line(trout_runtime::compiled_abi::format_f64(v).into_bytes());
                    }
                    MirStmt::PrintStr { text } => {
                        self.line(text.as_bytes().to_vec());
                    }
                    MirStmt::PrintBytes { ptr, len } => {
                        let pid = eval_op(ptr, &env)?.as_ptr()?;
                        let n = eval_op(len, &env)?.as_i64()?.max(0) as usize;
                        let bytes = (0..n)
                            .map(|i| self.byte_at(pid, i))
                            .collect::<Result<Vec<_>, _>>()?;
                        self.line(bytes);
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

fn eval_op(op: &MirOperand, env: &BTreeMap<String, MVal>) -> Result<MVal, InterpError> {
    match op {
        MirOperand::ConstI64(n) => Ok(MVal::I64(*n)),
        MirOperand::ConstF32(b) => Ok(MVal::F32(*b)),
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

#[cfg(test)]
mod memory_tests {
    use super::*;
    #[test]
    fn reservation_materializes_only_words_that_are_touched() {
        let mut m = Machine {
            files: Default::default(),
            fns: BTreeMap::new(),
            mem: vec![vec![MVal::I64(0)]],
            bytes: BTreeMap::new(),
            mapped_files: BTreeMap::new(),
            virtuals: BTreeMap::new(),
            views: BTreeMap::new(),
            pool_slice_overhead: 16,
            stdout: vec![],
            stdout_bytes: vec![],
            stderr_bytes: vec![],
            steps: 0,
            max_steps: 50,
        };
        let p = m
            .exec_fn("trout_rt_vm_map", &[MVal::Ptr(0), MVal::I64(8192)])
            .unwrap()
            .as_ptr()
            .unwrap();
        assert!(
            m.mem[p].is_empty(),
            "a virtual reservation eagerly committed the entire mapping"
        );
        m.store_byte(p, 8191, 255).unwrap();
        assert_eq!(m.byte_at(p, 8190).unwrap(), 0);
        assert_eq!(m.byte_at(p, 8191).unwrap(), 255);
        assert!(m.store_byte(p, 8192, 1).is_err());
        m.exec_fn("trout_rt_vm_drop", &[MVal::Ptr(0)]).unwrap();
        assert!(m.byte_at(p, 8191).is_err());
    }
}
