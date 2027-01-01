//! A pool descriptor contains a storage pointer, metadata word count and capacity.
//! Elements copy their complete monomorphized MIR layout into the payload area.
use super::*;
use MirOperand::{ConstI64 as C, Local};
use trout_runtime::pool_table as table;
mod chunks;
mod spans;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PoolKind {
    Arena,
    Slice,
    Slot,
    Shared,
}

impl PoolKind {
    pub(super) fn named(name: &str) -> Option<Self> {
        Some(match name {
            "ArenaPool" => Self::Arena,
            "SlicePool" => Self::Slice,
            "SlotPool" => Self::Slot,
            "SharedPool" => Self::Shared,
            _ => return None,
        })
    }
}

struct Storage {
    base: String,
    metadata: MirOperand,
    capacity: MirOperand,
}

impl WorkspaceIndex {
    pub(super) fn owns_pool(&self, ty: &ResolvedTy) -> bool {
        match ty {
            ResolvedTy::Pool { .. } | ResolvedTy::Chunk => true,
            ResolvedTy::Tuple(items)
            | ResolvedTy::Enum {
                type_args: items, ..
            } => items.iter().any(|t| self.owns_pool(t)),
            ResolvedTy::Struct { name, type_args } => self
                .struct_fields(name, type_args)
                .is_ok_and(|fields| fields.iter().any(|(_, t, _)| self.owns_pool(t))),
            _ => false,
        }
    }
}

impl FnLowerer<'_> {
    pub(super) fn split_stack(
        &mut self,
        parent: &str,
        args: &[CallArg],
    ) -> Result<LoweredVal, LowerError> {
        let [a, b] = args else {
            return Err(err("try_split requires two byte capacities"));
        };
        let a = self.int_expr(&a.expr)?;
        let b = self.int_expr(&b.expr)?;
        let used = self.word(parent, 2);
        let capacity = self.word(parent, 1);
        let left = self.math(MirBinOp::Sub, capacity, used.clone());
        let room = self.math(MirBinOp::Sub, left.clone(), a.clone());
        let checks = [
            self.compare(a.clone(), MirCmp::Ge, C(0)),
            self.compare(b.clone(), MirCmp::Ge, C(0)),
            self.compare(a.clone(), MirCmp::Le, left),
            self.compare(b.clone(), MirCmp::Le, room),
        ];
        let ok = checks
            .into_iter()
            .reduce(|x, y| self.math(MirBinOp::BitAnd, x, y))
            .unwrap();
        let pair = ResolvedTy::Tuple(vec![ResolvedTy::Chunk, ResolvedTy::Chunk]);
        let result = self.tagged("Result", &pair, ok, |this| {
            let base = this.resource_base(parent);
            let out = this.alloc_aggregate("subpools", &pair)?;
            let mut cursor = used;
            for (i, cap) in [a, b].into_iter().enumerate() {
                let hdr = this.fresh_local("subpool_header", MirType::PoolPtr);
                this.emit(MirStmt::StackAllocWords {
                    dst: hdr.clone(),
                    words: 3,
                });
                // Empty children share the parent's cleanup identity even at the end of its storage.
                let nonempty = this.compare(cap.clone(), MirCmp::Ne, C(0));
                let offset = this.math(MirBinOp::Mul, cursor.clone(), nonempty);
                let data = this.ptr_offset(&base, offset);
                this.init_stack_header(&hdr, Local(data), cap.clone());
                let chunk = this.chunk_handle(Local(hdr))?;
                this.store_val_into_words(&chunk, &out, i as u64)?;
                cursor = this.math(MirBinOp::Add, cursor, cap);
            }
            this.put_word(parent, 2, cursor);
            Ok(LoweredVal::AggregatePtr {
                ptr_local: out,
                ty: pair.clone(),
            })
        })?;
        if let LoweredVal::AggregatePtr { ptr_local, .. } = &result {
            let owner = self.regions.scope_origin("a split pool");
            self.regions.mark(ptr_local, owner);
        }
        Ok(result)
    }

    pub(super) fn pool_constructor(
        &mut self,
        callee: &Expr,
        args: &[CallArg],
        expected: Option<&ResolvedTy>,
    ) -> Result<Option<LoweredVal>, LowerError> {
        let (path, types) = match &callee.kind {
            ExprKind::Path(p) => (p, &[][..]),
            ExprKind::Bracket { target, items } => match &target.kind {
                ExprKind::Path(p) => (p, items.as_slice()),
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        let [name, method] = path.segments.as_slice() else {
            return Ok(None);
        };
        if name.name == "TaskPool" && method.name == "fixed" {
            let cap = self.scalar_arg(args)?;
            return Ok(Some(LoweredVal::Scalar {
                op: cap,
                ty: ResolvedTy::TaskPool,
            }));
        }
        if name.name == "StackPool" && method.name == "try_reserve" {
            let cap = self.scalar_arg(args)?;
            return self.reserve_stack(cap).map(Some);
        }
        let Some(kind) = PoolKind::named(&name.name) else {
            return Ok(None);
        };
        if !matches!(method.name.as_str(), "fixed" | "try_reserve") {
            return Ok(None);
        }
        let expected = match expected {
            Some(ResolvedTy::Enum { name, type_args }) if name == "Result" => type_args.first(),
            e => e,
        };
        let explicit = self.type_arguments(types)?;
        let (elem, typed) = match (explicit.as_slice(), expected) {
            ([t], _) => (t.clone(), true),
            (
                [],
                Some(ResolvedTy::Pool {
                    kind: want,
                    elem,
                    typed,
                }),
            ) if *want == kind => ((**elem).clone(), *typed),
            ([], _) => (ResolvedTy::Int(IntKind::I64), false),
            _ => return Err(err("expected one pool element type")),
        };
        let ty = ResolvedTy::Pool {
            kind,
            elem: Box::new(elem.clone()),
            typed,
        };
        let width = if kind == PoolKind::Shared {
            1
        } else {
            self.element_bytes(&elem)?
        };
        let meta_stride = if kind == PoolKind::Slot { 2 } else { 0 };
        let val = if method.name == "fixed" {
            let [arg] = args else {
                return Err(err("fixed pool requires one constant capacity"));
            };
            let cap = self
                .eval_const_u64(&arg.expr)
                .and_then(|n| i64::try_from(n).ok())
                .ok_or_else(|| err("invalid fixed pool capacity"))?;
            let meta = table::HEADER + meta_stride * cap.min(i64::from(u32::MAX));
            let total = cap
                .checked_mul(width)
                .and_then(|n| n.checked_add(7))
                .map(|n| n / 8)
                .and_then(|n| n.checked_add(meta))
                .and_then(|n| {
                    if kind == PoolKind::Shared {
                        n.checked_add(chunks::header_words(cap)?)
                    } else {
                        Some(n)
                    }
                })
                .filter(|n| *n < i64::from(i32::MAX) / 8)
                .ok_or_else(|| err("fixed pool exceeds target frame limit"))?;
            let base = self.fresh_local("pool_buffer", MirType::PtrI64);
            self.emit(MirStmt::StackAllocWords {
                dst: base.clone(),
                words: total as u64,
            });
            if kind == PoolKind::Shared {
                self.regions
                    .file_owners
                    .last_mut()
                    .unwrap()
                    .push((base.clone(), C(total * 8)));
            }
            self.init_table(
                Storage {
                    base,
                    metadata: C(meta),
                    capacity: C(cap),
                },
                &ty,
                false,
            )?
        } else {
            let cap = self.scalar_arg(args)?;
            self.reserve_table(cap, width, meta_stride, &ty)?
        };
        Ok(Some(val))
    }

    fn reserve_table(
        &mut self,
        cap: MirOperand,
        width: i64,
        stride: i64,
        ty: &ResolvedTy,
    ) -> Result<LoweredVal, LowerError> {
        let max = i64::from(u32::MAX).min((i64::MAX - 8 * table::HEADER) / (width + 8 * stride));
        let lo = self.compare(cap.clone(), MirCmp::Ge, C(0));
        let hi = self.compare(cap.clone(), MirCmp::Le, C(max));
        let valid = self.math(MirBinOp::BitAnd, lo, hi);
        let base = self.fresh_local("mapping", MirType::PtrI64);
        let meta_slots = self.math(MirBinOp::Mul, cap.clone(), C(stride));
        let metadata = self.math(MirBinOp::Add, meta_slots, C(table::HEADER));
        let allocate = self.fresh_bb("reserve");
        let done = self.fresh_bb("reserved");
        let bad = self.fresh_bb("invalid_capacity");
        self.branch(valid, &allocate, &bad);
        self.start_block(bad);
        self.emit(MirStmt::Assign {
            dst: base.clone(),
            val: C(0),
        });
        self.terminate(MirTerminator::Jump(done.clone()));
        self.start_block(allocate);
        let payload = self.math(MirBinOp::Mul, cap.clone(), C(width));
        let prefix = self.math(MirBinOp::Mul, metadata.clone(), C(8));
        let bytes = self.math(MirBinOp::Add, prefix, payload);
        let bytes = if matches!(
            ty,
            ResolvedTy::Pool {
                kind: PoolKind::Shared,
                ..
            }
        ) {
            self.shared_extent(cap.clone(), bytes)
        } else {
            bytes
        };
        let mapped = self.vm_map(bytes, true);
        self.emit(MirStmt::Assign {
            dst: base.clone(),
            val: mapped,
        });
        self.terminate(MirTerminator::Jump(done.clone()));
        self.start_block(done);
        let ok = self.nonnull(&Local(base.clone()));
        self.tagged("Result", ty, ok, |this| {
            this.init_table(
                Storage {
                    base,
                    metadata,
                    capacity: cap,
                },
                ty,
                true,
            )
        })
    }

    fn init_table(
        &mut self,
        storage: Storage,
        ty: &ResolvedTy,
        mapped: bool,
    ) -> Result<LoweredVal, LowerError> {
        let id = self.table_op(
            &storage,
            table::INIT,
            storage.capacity.clone(),
            C(mapped.into()),
        );
        let ok = self.compare(id, MirCmp::Gt, C(0));
        self.emit_trap_if_zero(ok, 106);
        if matches!(
            ty,
            ResolvedTy::Pool {
                kind: PoolKind::Shared,
                ..
            }
        ) {
            self.init_tiny_chunks(&storage);
        }
        let ptr = self.alloc_aggregate("pool_desc", ty)?;
        self.emit(MirStmt::StorePtr {
            base: ptr.clone(),
            idx: C(0),
            val: Local(storage.base),
        });
        self.put_word(&ptr, 1, storage.metadata);
        self.put_word(&ptr, 2, storage.capacity);
        Ok(LoweredVal::AggregatePtr {
            ptr_local: ptr,
            ty: ty.clone(),
        })
    }

    pub(super) fn branch(&mut self, cond: MirOperand, yes: &str, no: &str) {
        self.terminate(MirTerminator::BranchCmp {
            lhs: cond,
            cmp: MirCmp::Ne,
            rhs: C(0),
            then_bb: yes.into(),
            else_bb: no.into(),
        });
    }

    fn table_op(&mut self, s: &Storage, op: i64, a: MirOperand, b: MirOperand) -> MirOperand {
        self.runtime_call(
            "trout_rt_pool_op",
            MirType::I64,
            vec![
                (Local(s.base.clone()), MirType::PtrI64),
                (s.metadata.clone(), MirType::I64),
                (C(op), MirType::I64),
                (a, MirType::I64),
                (b, MirType::I64),
            ],
        )
    }

    pub(super) fn tagged(
        &mut self,
        name: &str,
        inner: &ResolvedTy,
        ok: MirOperand,
        payload: impl FnOnce(&mut Self) -> Result<LoweredVal, LowerError>,
    ) -> Result<LoweredVal, LowerError> {
        let mut args = vec![inner.clone()];
        if name == "Result" {
            args.push(ResolvedTy::Enum {
                name: "PoolFull".into(),
                type_args: vec![],
            });
        }
        let ty = ResolvedTy::Enum {
            name: name.into(),
            type_args: args,
        };
        let ptr = self.alloc_aggregate("pool_result", &ty)?;
        for i in 1..self.index.word_count(&ty)? {
            self.put_word(&ptr, i as i64, C(0));
        }
        self.put_word(&ptr, 0, ok.clone());
        let yes = self.fresh_bb("payload");
        let done = self.fresh_bb("pool_done");
        self.branch(ok, &yes, &done);
        self.start_block(yes);
        let value = payload(self)?;
        self.store_val_into_words(&value, &ptr, 1)?;
        self.terminate(MirTerminator::Jump(done.clone()));
        self.start_block(done);
        Ok(LoweredVal::AggregatePtr { ptr_local: ptr, ty })
    }

    fn token(
        &mut self,
        s: &Storage,
        ty: &ResolvedTy,
        index: MirOperand,
        generation: MirOperand,
    ) -> Result<LoweredVal, LowerError> {
        if matches!(ty, ResolvedTy::Int(_)) {
            return Ok(integer(index));
        }
        let ptr = self.alloc_aggregate("pool_key", ty)?;
        let id = self.word(&s.base, 0);
        self.put_word(&ptr, 0, id);
        self.put_word(&ptr, 1, index);
        self.put_word(&ptr, 2, generation);
        Ok(LoweredVal::AggregatePtr {
            ptr_local: ptr,
            ty: ty.clone(),
        })
    }

    fn element_address(
        &mut self,
        s: &Storage,
        elem: &ResolvedTy,
        index: MirOperand,
    ) -> Result<String, LowerError> {
        let width = self.element_bytes(elem)?;
        let idx = self.math(MirBinOp::Mul, index, C(width));
        let prefix = self.math(MirBinOp::Mul, s.metadata.clone(), C(8));
        let bytes = self.math(MirBinOp::Add, prefix, idx);
        Ok(self.ptr_offset(&s.base, bytes))
    }

    pub(super) fn pool_method(
        &mut self,
        header: &str,
        kind: PoolKind,
        elem: &ResolvedTy,
        typed: bool,
        method: &str,
        args: &[CallArg],
    ) -> Result<LoweredVal, LowerError> {
        let base = self.fresh_local("pool_base", MirType::PtrI64);
        self.emit(MirStmt::LoadPtr {
            dst: base.clone(),
            base: header.into(),
            idx: C(0),
        });
        let s = Storage {
            base,
            metadata: self.word(header, 1),
            capacity: self.word(header, 2),
        };
        let key = ResolvedTy::PoolKey(kind, Box::new(elem.clone()));
        let local_idx = ResolvedTy::Int(IntKind::I64);
        let handle = if kind == PoolKind::Slot || typed && kind == PoolKind::Arena {
            &key
        } else {
            &local_idx
        };
        match (method, args) {
            ("retired_count", []) if kind == PoolKind::Slot => Ok(integer(self.word(&s.base, 5))),
            ("len" | "remaining", []) if kind == PoolKind::Shared => {
                let len = self.table_op(&s, table::LENGTH, C(0), C(0));
                Ok(integer(if method == "len" {
                    len
                } else {
                    self.math(MirBinOp::Sub, s.capacity, len)
                }))
            }
            ("len", []) => Ok(integer(self.word(&s.base, 2))),
            ("cap", []) => Ok(integer(s.capacity)),
            ("remaining", []) => {
                let live = self.word(&s.base, 2);
                let available = self.math(MirBinOp::Sub, s.capacity, live);
                let retired = self.word(&s.base, 5);
                Ok(integer(self.math(MirBinOp::Sub, available, retired)))
            }
            ("reset", []) if kind == PoolKind::Arena => {
                self.table_op(&s, table::INIT, s.capacity.clone(), C(1));
                Ok(LoweredVal::Unit)
            }
            ("mark", []) if kind == PoolKind::Slice => {
                let n = self.word(&s.base, 2);
                self.token(&s, &key, n, C(0))
            }
            ("rollback_to", [arg]) if kind == PoolKind::Slice => {
                let (id, pos, _) = self.read_key(arg, &key)?;
                let res = self.table_op(&s, table::ROLLBACK, id, pos);
                let ok = self.compare(res, MirCmp::Ge, C(0));
                self.emit_trap_if_zero(ok, 107);
                Ok(LoweredVal::Unit)
            }
            ("try_push_slice", [arg]) if kind == PoolKind::Slice => {
                self.append_slice(&s, elem, arg)
            }
            ("get_span", [arg]) if kind == PoolKind::Slice => self.view_span(&s, elem, arg),
            ("try_chunk", [_]) if kind == PoolKind::Shared => self.claim_chunk(&s, args),
            ("try_push", [arg]) if matches!(kind, PoolKind::Slice | PoolKind::Arena) => {
                self.push_value(&s, elem, handle, arg, false)
            }
            ("try_insert", [arg]) if kind == PoolKind::Slot => {
                self.push_value(&s, elem, handle, arg, true)
            }
            ("get" | "get_detached" | "remove", [arg])
                if kind != PoolKind::Shared && (method != "remove" || kind == PoolKind::Slot) =>
            {
                let index = self.lookup(&s, kind, handle, arg, method == "remove")?;
                let ok = self.compare(index.clone(), MirCmp::Ge, C(0));
                self.tagged("Option", elem, ok, |this| {
                    let addr = this.element_address(&s, elem, index)?;
                    this.load_element(&addr, elem)
                })
            }
            _ => Err(err(format!(
                "invalid {kind:?} method or argument count: {method}"
            ))),
        }
    }

    fn push_value(
        &mut self,
        s: &Storage,
        elem: &ResolvedTy,
        handle: &ResolvedTy,
        arg: &CallArg,
        slot: bool,
    ) -> Result<LoweredVal, LowerError> {
        let value = self.lower_expr(&arg.expr, Some(elem))?;
        if &value.ty() != elem {
            return Err(err("pool element type mismatch"));
        }
        let idx = self.table_op(
            s,
            if slot { table::INSERT } else { table::PUSH },
            C(0),
            C(0),
        );
        let ok = self.compare(idx.clone(), MirCmp::Ge, C(0));
        self.tagged("Result", handle, ok, |this| {
            let dest = this.element_address(s, elem, idx.clone())?;
            this.store_element(&dest, &value, elem)?;
            let generation = if slot {
                this.table_op(s, table::GENERATION, idx.clone(), C(0))
            } else {
                C(0)
            };
            this.token(s, handle, idx, generation)
        })
    }

    fn read_key(
        &mut self,
        arg: &CallArg,
        key: &ResolvedTy,
    ) -> Result<(MirOperand, MirOperand, MirOperand), LowerError> {
        let value = self.lower_expr(&arg.expr, None)?;
        let LoweredVal::AggregatePtr { ptr_local, ty } = value else {
            return Err(err("expected pool handle or mark"));
        };
        if &ty != key {
            return Err(err("pool handle element type mismatch"));
        }
        Ok((
            self.word(&ptr_local, 0),
            self.word(&ptr_local, 1),
            self.word(&ptr_local, 2),
        ))
    }

    fn lookup(
        &mut self,
        s: &Storage,
        kind: PoolKind,
        key: &ResolvedTy,
        arg: &CallArg,
        remove: bool,
    ) -> Result<MirOperand, LowerError> {
        let (same, idx, generation) = if matches!(key, ResolvedTy::PoolKey(..)) {
            let (id, idx, generation) = self.read_key(arg, key)?;
            let owner = self.word(&s.base, 0);
            (self.compare(id, MirCmp::Eq, owner), idx, generation)
        } else {
            (C(1), self.scalar_arg(std::slice::from_ref(arg))?, C(0))
        };
        let out = self.fresh_local("found", MirType::I64);
        self.emit(MirStmt::Assign {
            dst: out.clone(),
            val: C(-1),
        });
        let check = self.fresh_bb("check_owner");
        let done = self.fresh_bb("lookup_done");
        self.branch(same, &check, &done);
        self.start_block(check);
        if kind == PoolKind::Slot {
            let found = self.table_op(
                s,
                if remove { table::REMOVE } else { table::GET },
                idx,
                generation,
            );
            self.emit(MirStmt::Assign {
                dst: out.clone(),
                val: found,
            });
        } else {
            let len = self.word(&s.base, 2);
            let fits = self.compare(idx.clone(), MirCmp::Lt, len);
            let hit = self.fresh_bb("index_hit");
            self.branch(fits, &hit, &done);
            self.start_block(hit);
            self.emit(MirStmt::Assign {
                dst: out.clone(),
                val: idx,
            });
        }
        self.terminate(MirTerminator::Jump(done.clone()));
        self.start_block(done);
        Ok(Local(out))
    }
}

fn integer(op: MirOperand) -> LoweredVal {
    LoweredVal::Scalar {
        op,
        ty: ResolvedTy::Int(IntKind::I64),
    }
}
