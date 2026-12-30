use super::*;
use MirOperand::{ConstI64 as C, Local};
use trout_runtime::standard_io::{Op, Subsystem};

impl FnLowerer<'_> {
    pub(super) fn mapped_bytes(&mut self, handle: &CallArg) -> Result<LoweredVal, LowerError> {
        let id = self.int_expr(&handle.expr)?;
        let view = self.alloc_aggregate("mapped_bytes", &ResolvedTy::Bytes)?;
        let len = self.call_buffer(Op::MmapLength, view.clone(), C(0), id.clone(), C(0));
        let address = self.call_buffer(Op::MmapAddress, view.clone(), C(0), id, C(0));
        self.put_word(&view, 0, address);
        self.put_word(&view, 1, len);
        Ok(LoweredVal::AggregatePtr {
            ptr_local: view,
            ty: ResolvedTy::Bytes,
        })
    }

    pub(super) fn crypto_buffers(
        &mut self,
        args: &[CallArg],
        ops: &[Op],
    ) -> Result<LoweredVal, LowerError> {
        let mut views = self.crypto_views(args, ops)?;
        let (finish, dest, dest_len) = views.pop().expect("crypto operation has buffers");
        Ok(LoweredVal::Scalar {
            op: self.finish_crypto_buffers(views, finish, dest, dest_len),
            ty: ResolvedTy::Int(IntKind::I64),
        })
    }

    fn crypto_views(
        &mut self,
        args: &[CallArg],
        ops: &[Op],
    ) -> Result<Vec<(Op, String, MirOperand)>, LowerError> {
        if args.len() != ops.len() {
            return Err(err("incorrect number of crypto buffers"));
        }
        // Evaluate every argument first. A nested call or an await must complete
        // before any provider state is staged in the thread-local runtime.
        let mut views = Vec::with_capacity(args.len());
        for (arg, &op) in args.iter().zip(ops) {
            let (ty, ptr, len, _) = self.view_parts(&arg.expr)?;
            let mode = if op.writes() {
                ParamMode::Mut
            } else {
                ParamMode::In
            };
            if ty != ResolvedTy::Bytes || arg.mode != mode {
                return Err(err(
                    "crypto requires Bytes inputs and a mut Bytes destination",
                ));
            }
            views.push((op, ptr, len));
        }
        Ok(views)
    }

    fn finish_crypto_buffers(
        &mut self,
        views: Vec<(Op, String, MirOperand)>,
        finish: Op,
        dest: String,
        dest_len: MirOperand,
    ) -> MirOperand {
        for (op, ptr, len) in views {
            let arg = if matches!(op, Op::HkdfInfo | Op::Hkdf512Info) {
                dest_len.clone()
            } else {
                C(0)
            };
            self.call_buffer(op, ptr, len, arg, C(0));
        }
        self.call_buffer(finish, dest, dest_len, C(0), C(0))
    }

    pub(super) fn aead_bytes(
        &mut self,
        p: &CallArg,
        inputs: &[CallArg],
        payload: Op,
    ) -> Result<LoweredVal, LowerError> {
        let is_seal = payload == Op::AeadPlaintext;
        self.aead_bytes_with(
            p,
            inputs,
            &[Op::AeadKey, Op::AeadNonce, payload, Op::AeadAad],
            Op::AeadOutput,
            is_seal,
        )
    }

    pub(super) fn aes_gcm_bytes(
        &mut self,
        p: &CallArg,
        inputs: &[CallArg],
        payload: Op,
    ) -> Result<LoweredVal, LowerError> {
        let is_seal = payload == Op::AesGcmPlaintext;
        self.aead_bytes_with(
            p,
            inputs,
            &[Op::AesGcmKey, Op::AesGcmNonce, payload, Op::AesGcmAad],
            Op::AesGcmOutput,
            is_seal,
        )
    }

    fn aead_bytes_with(
        &mut self,
        p: &CallArg,
        inputs: &[CallArg],
        ops: &[Op; 4],
        output_op: Op,
        is_seal: bool,
    ) -> Result<LoweredVal, LowerError> {
        if p.mode != ParamMode::Mut {
            return Err(err(
                "authenticated encryption requires a mut destination pool",
            ));
        }
        let pool = self.extract_pool_arg(p, "authenticated encryption")?;
        // Stage the payload first so the provider can borrow AAD directly.
        let views = self.crypto_views(inputs, ops)?;
        let size_op = if is_seal {
            MirBinOp::Add
        } else {
            MirBinOp::Sub
        };
        let (_, _, payload_len) = &views[2];
        let output_len = self.math(size_op, payload_len.clone(), C(16));
        // All user expressions have completed. Only this allocation can advance
        // the pool until the synchronous provider call returns.
        let before = self.word(&pool, 2);
        let (ok, ptr, len) = self.alloc_filled_bytes(pool.clone(), output_len, C(0));
        let error = self.fresh_local("aead_error", MirType::I64);
        self.emit(MirStmt::Assign {
            dst: error.clone(),
            val: C(-3),
        });
        let run = self.fresh_bb("aead_run");
        let failed = self.fresh_bb("aead_failed");
        let done = self.fresh_bb("aead_done");
        self.branch(Local(ok.clone()), &run, &done);
        self.start_block(run);
        let written = self.finish_crypto_buffers(views, output_op, ptr.clone(), Local(len.clone()));
        let success = self.compare(written.clone(), MirCmp::Eq, Local(len.clone()));
        self.branch(success, &done, &failed);
        self.start_block(failed);
        self.put_word(&pool, 2, before);
        self.emit(MirStmt::Assign {
            dst: ok.clone(),
            val: C(0),
        });
        self.emit(MirStmt::Assign {
            dst: error.clone(),
            val: written,
        });
        self.start_block(done);
        let result = ResolvedTy::Enum {
            name: "Result".into(),
            type_args: vec![ResolvedTy::Bytes, ResolvedTy::Int(IntKind::I64)],
        };
        self.view_result(result, ok, ptr, len, Local(error))
    }

    pub(super) fn argon2id_buffers(&mut self, args: &[CallArg]) -> Result<LoweredVal, LowerError> {
        let [password, salt, mem, iters, par, out] = args else {
            return Err(err(
                "core::argon2id_hash expects (password, salt, memory_kib, iterations, parallelism, mut out)",
            ));
        };
        let (pwd_ty, pwd_ptr, pwd_len, _) = self.view_parts(&password.expr)?;
        if pwd_ty != ResolvedTy::Bytes || password.mode != ParamMode::In {
            return Err(err("argon2id password requires Bytes"));
        }
        let (salt_ty, salt_ptr, salt_len, _) = self.view_parts(&salt.expr)?;
        if salt_ty != ResolvedTy::Bytes || salt.mode != ParamMode::In {
            return Err(err("argon2id salt requires Bytes"));
        }
        let mem = self.int_expr(&mem.expr)?;
        let iters = self.int_expr(&iters.expr)?;
        let par = self.int_expr(&par.expr)?;
        let (out_ty, out_ptr, out_len, _) = self.view_parts(&out.expr)?;
        if out_ty != ResolvedTy::Bytes || out.mode != ParamMode::Mut {
            return Err(err("argon2id destination requires mut Bytes"));
        }
        let slot = self.fresh_local("argon2_params", MirType::PtrI64);
        self.emit(MirStmt::StackAllocWords {
            dst: slot.clone(),
            words: 3,
        });
        self.emit(MirStmt::StoreI64 {
            base: slot.clone(),
            idx: C(0),
            val: mem,
            bounds_proven: true,
        });
        self.emit(MirStmt::StoreI64 {
            base: slot.clone(),
            idx: C(1),
            val: iters,
            bounds_proven: true,
        });
        self.emit(MirStmt::StoreI64 {
            base: slot.clone(),
            idx: C(2),
            val: par,
            bounds_proven: true,
        });
        self.call_buffer(Op::Argon2Password, pwd_ptr, pwd_len, C(0), C(0));
        self.call_buffer(Op::Argon2Salt, salt_ptr, salt_len, C(0), C(0));
        self.call_buffer(Op::Argon2Params, slot, C(24), out_len.clone(), C(0));
        let written = self.call_buffer(Op::Argon2Output, out_ptr, out_len, C(0), C(0));
        Ok(LoweredVal::Scalar {
            op: written,
            ty: ResolvedTy::Int(IntKind::I64),
        })
    }

    pub(super) fn handle_sign_buffers(
        &mut self,
        args: &[CallArg],
        msg_op: Op,
        out_op: Op,
    ) -> Result<LoweredVal, LowerError> {
        let [handle, message, out] = args else {
            return Err(err("signing expects (handle, message, mut out)"));
        };
        let handle = self.int_expr(&handle.expr)?;
        let (msg_ty, msg_ptr, msg_len, _) = self.view_parts(&message.expr)?;
        if msg_ty != ResolvedTy::Bytes || message.mode != ParamMode::In {
            return Err(err("signing message requires Bytes"));
        }
        let (out_ty, out_ptr, out_len, _) = self.view_parts(&out.expr)?;
        if out_ty != ResolvedTy::Bytes || out.mode != ParamMode::Mut {
            return Err(err("signing destination requires mut Bytes"));
        }
        self.call_buffer(msg_op, msg_ptr, msg_len, handle, C(0));
        let written = self.call_buffer(out_op, out_ptr, out_len, C(0), C(0));
        Ok(LoweredVal::Scalar {
            op: written,
            ty: ResolvedTy::Int(IntKind::I64),
        })
    }

    pub(super) fn x25519_dh_bytes(
        &mut self,
        p: &CallArg,
        handle: &CallArg,
        peer: &CallArg,
    ) -> Result<LoweredVal, LowerError> {
        if p.mode != ParamMode::Mut {
            return Err(err("X25519 key agreement requires a mut destination pool"));
        }
        let pool = self.extract_pool_arg(p, "X25519 key agreement")?;
        let handle = self.int_expr(&handle.expr)?;
        let (ty, peer_ptr, peer_len, _) = self.view_parts(&peer.expr)?;
        if ty != ResolvedTy::Bytes || peer.mode != ParamMode::In {
            return Err(err("X25519 key agreement requires a Bytes peer public key"));
        }
        // Compute and validate the shared secret before allocating in the destination pool
        // so low-order points never write to or consume space in the caller's pool.
        let staged = self.call_buffer(Op::X25519DhPeer, peer_ptr.clone(), peer_len, handle, C(0));
        let ok = self.fresh_local("dh_ok", MirType::I64);
        let ptr = self.fresh_local("dh_ptr", MirType::PtrI64);
        let len = self.fresh_local("dh_len", MirType::I64);
        let error = self.fresh_local("dh_error", MirType::I64);
        self.emit(MirStmt::Assign {
            dst: ok.clone(),
            val: C(0),
        });
        self.emit(MirStmt::Assign {
            dst: ptr.clone(),
            val: Local(peer_ptr.clone()),
        });
        self.emit(MirStmt::Assign {
            dst: len.clone(),
            val: C(0),
        });
        self.emit(MirStmt::Assign {
            dst: error.clone(),
            val: staged.clone(),
        });
        let alloc_bb = self.fresh_bb("dh_alloc");
        let copy_bb = self.fresh_bb("dh_copy");
        let pool_full_bb = self.fresh_bb("dh_pool_full");
        let copy_fail_bb = self.fresh_bb("dh_copy_fail");
        let done_bb = self.fresh_bb("dh_done");
        let staged_ok = self.compare(staged, MirCmp::Eq, C(0));
        self.branch(staged_ok, &alloc_bb, &done_bb);

        self.start_block(alloc_bb);
        let before = self.word(&pool, 2);
        let (alloc_ok, alloc_ptr, alloc_len) = self.alloc_filled_bytes(pool.clone(), C(32), C(0));
        self.branch(Local(alloc_ok), &copy_bb, &pool_full_bb);

        self.start_block(pool_full_bb);
        self.call_buffer(Op::CryptoClearPending, peer_ptr, C(0), C(0), C(0));
        self.emit(MirStmt::Assign {
            dst: error.clone(),
            val: C(-5),
        });
        self.terminate(MirTerminator::Jump(done_bb.clone()));

        self.start_block(copy_bb);
        let written = self.call_buffer(
            Op::X25519DhOut,
            alloc_ptr.clone(),
            Local(alloc_len.clone()),
            C(0),
            C(0),
        );
        self.emit(MirStmt::Assign {
            dst: ptr.clone(),
            val: Local(alloc_ptr),
        });
        self.emit(MirStmt::Assign {
            dst: len.clone(),
            val: Local(alloc_len.clone()),
        });
        self.emit(MirStmt::Assign {
            dst: ok.clone(),
            val: C(1),
        });
        let success = self.compare(written.clone(), MirCmp::Eq, Local(alloc_len));
        self.branch(success, &done_bb, &copy_fail_bb);

        self.start_block(copy_fail_bb);
        self.put_word(&pool, 2, before);
        self.emit(MirStmt::Assign {
            dst: ok.clone(),
            val: C(0),
        });
        self.emit(MirStmt::Assign {
            dst: error.clone(),
            val: written,
        });
        self.start_block(done_bb);
        let result = ResolvedTy::Enum {
            name: "Result".into(),
            type_args: vec![ResolvedTy::Bytes, ResolvedTy::Int(IntKind::I64)],
        };
        self.view_result(result, ok, ptr, len, Local(error))
    }

    pub(super) fn resource_base(&mut self, header: &str) -> String {
        let base = self.fresh_local("resource_base", MirType::PtrI64);
        self.emit(MirStmt::LoadPtr {
            dst: base.clone(),
            base: header.into(),
            idx: C(0),
        });
        base
    }

    pub(super) fn resource_owner(&mut self, arg: &CallArg) -> Result<MirOperand, LowerError> {
        let header = self.extract_pool_arg(arg, "resource owner")?;
        Ok(Local(self.resource_base(&header)))
    }

    pub(super) fn buffer_op(&mut self, op: Op, args: &[CallArg]) -> Result<LoweredVal, LowerError> {
        if op == Op::MmapOpen {
            let [pool, file, bound] = args else {
                return Err(err("mapping requires a pool, file and byte bound"));
            };
            let owner = self.resource_owner(pool)?;
            let id = self.int_expr(&file.expr)?;
            let limit = self.int_expr(&bound.expr)?;
            let word = self.fresh_local("mapping_bound", MirType::PtrI64);
            self.emit(MirStmt::StackAllocWords {
                dst: word.clone(),
                words: 1,
            });
            self.put_word(&word, 0, limit);
            return Ok(LoweredVal::Scalar {
                op: self.call_buffer(op, word, C(8), id, owner),
                ty: ResolvedTy::Int(IntKind::I64),
            });
        }
        if trout_runtime::standard_io::vectored::operation(op as i64).is_some() {
            let [vectors, handle] = args else {
                return Err(err("vectored I/O expects a slice of Bytes and a handle"));
            };
            let (ty, ptr, count, width) = self.view_parts(&vectors.expr)?;
            let mode = if trout_runtime::standard_io::vectored::reading(op) {
                ParamMode::Mut
            } else {
                ParamMode::In
            };
            if ty != ResolvedTy::Slice(Box::new(ResolvedTy::Bytes)) || vectors.mode != mode {
                return Err(err(
                    "vectored I/O requires Slice[Bytes] and a mutable destination for reads",
                ));
            }
            let handle = self.int_expr(&handle.expr)?;
            let size = self.math(MirBinOp::Mul, count, C(width));
            return Ok(LoweredVal::Scalar {
                op: self.call_buffer(op, ptr, size, handle, C(0)),
                ty: ResolvedTy::Int(IntKind::I64),
            });
        }
        if trout_runtime::threads::operation(op as i64).is_some() {
            return self.thread_buffer(op, args);
        }
        if op == Op::WriteDecimalFixed {
            let [dst, bits, decimals] = args else {
                return Err(err(
                    "fixed formatting expects a destination, float bits and precision",
                ));
            };
            let (ty, ptr, len, _) = self.view_parts(&dst.expr)?;
            if ty != ResolvedTy::Bytes || dst.mode != ParamMode::Mut {
                return Err(err("fixed formatting requires a mutable Bytes destination"));
            }
            let bits = self.int_expr(&bits.expr)?;
            let decimals = self.int_expr(&decimals.expr)?;
            // Stage only after evaluating all user expressions. Neither call suspends.
            self.call_buffer(Op::DecimalPrecision, ptr.clone(), C(0), decimals, C(0));
            return Ok(LoweredVal::Scalar {
                op: self.call_buffer(op, ptr, len, bits, C(0)),
                ty: ResolvedTy::Int(IntKind::I64),
            });
        }
        if op == Op::FileSeek {
            let [handle, offset, whence] = args else {
                return Err(err("core::fs_seek expects (handle, offset, whence)"));
            };
            let handle = self.int_expr(&handle.expr)?;
            let offset = self.int_expr(&offset.expr)?;
            let whence = self.int_expr(&whence.expr)?;
            let slot = self.fresh_local("seek_args", MirType::PtrI64);
            self.emit(MirStmt::StackAllocWords {
                dst: slot.clone(),
                words: 2,
            });
            self.emit(MirStmt::StoreI64 {
                base: slot.clone(),
                idx: C(0),
                val: offset,
                bounds_proven: true,
            });
            self.emit(MirStmt::StoreI64 {
                base: slot.clone(),
                idx: C(1),
                val: whence,
                bounds_proven: true,
            });
            return Ok(LoweredVal::Scalar {
                op: self.call_buffer(Op::FileSeek, slot, C(16), handle, C(0)),
                ty: ResolvedTy::Int(IntKind::I64),
            });
        }
        if matches!(
            op,
            Op::ClockSleepNs
                | Op::FileSetLen
                | Op::NetShutdown
                | Op::NetSetNodelay
                | Op::NetMulticastLoopV4
                | Op::NetMulticastLoopV6
                | Op::NetMulticastTtl
                | Op::NetMulticastHops
                | Op::NetMulticastIfV4
                | Op::NetMulticastIfV6
                | Op::SecretEq
                | Op::CompressionBudget
                | Op::BlockingQuery
        ) {
            let [handle, val] = args else {
                return Err(err("runtime integer option op expects (handle, value)"));
            };
            let handle = self.int_expr(&handle.expr)?;
            let val = self.int_expr(&val.expr)?;
            let slot = self.fresh_local("opt_arg", MirType::PtrI64);
            self.emit(MirStmt::StackAllocWords {
                dst: slot.clone(),
                words: 1,
            });
            self.emit(MirStmt::StoreI64 {
                base: slot.clone(),
                idx: C(0),
                val,
                bounds_proven: true,
            });
            return Ok(LoweredVal::Scalar {
                op: self.call_buffer(op, slot, C(8), handle, C(0)),
                ty: ResolvedTy::Int(IntKind::I64),
            });
        }
        if op == Op::CoopSetConfig {
            let [cfg_arg, mode_arg] = args else {
                return Err(err("core::coop_set_config expects (cfg, mode)"));
            };
            let LoweredVal::AggregatePtr { ptr_local, ty } =
                self.lower_expr(&cfg_arg.expr, None)?
            else {
                return Err(err("core::coop_set_config expects CoopConfig struct"));
            };
            if self.index.word_count(&ty)? != 3 {
                return Err(err(
                    "core::coop_set_config expects 3-word CoopConfig struct",
                ));
            }
            let mode = self.int_expr(&mode_arg.expr)?;
            return Ok(LoweredVal::Scalar {
                op: self.call_buffer(Op::CoopSetConfig, ptr_local, C(24), mode, C(0)),
                ty: ResolvedTy::Int(IntKind::I64),
            });
        }
        if op == Op::BlockingSetConfig {
            let [cfg_arg] = args else {
                return Err(err("core::blocking_set_config expects (cfg)"));
            };
            let LoweredVal::AggregatePtr { ptr_local, ty } =
                self.lower_expr(&cfg_arg.expr, None)?
            else {
                return Err(err(
                    "core::blocking_set_config expects BlockingConfig struct",
                ));
            };
            if self.index.word_count(&ty)? != 4 {
                return Err(err(
                    "core::blocking_set_config expects 4-word BlockingConfig struct",
                ));
            }
            return Ok(LoweredVal::Scalar {
                op: self.call_buffer(Op::BlockingSetConfig, ptr_local, C(32), C(0), C(0)),
                ty: ResolvedTy::Int(IntKind::I64),
            });
        }
        if op == Op::BlockingRun {
            let [mode_arg, param_arg, timeout_arg] = args else {
                return Err(err("core::blocking_run expects (mode, param, timeout_ms)"));
            };
            let mode = self.int_expr(&mode_arg.expr)?;
            let param = self.int_expr(&param_arg.expr)?;
            let timeout_ms = self.int_expr(&timeout_arg.expr)?;
            let slot = self.fresh_local("blocking_run_args", MirType::PtrI64);
            self.emit(MirStmt::StackAllocWords {
                dst: slot.clone(),
                words: 3,
            });
            self.emit(MirStmt::StoreI64 {
                base: slot.clone(),
                idx: C(0),
                val: mode,
                bounds_proven: true,
            });
            self.emit(MirStmt::StoreI64 {
                base: slot.clone(),
                idx: C(1),
                val: param,
                bounds_proven: true,
            });
            self.emit(MirStmt::StoreI64 {
                base: slot.clone(),
                idx: C(2),
                val: timeout_ms,
                bounds_proven: true,
            });
            return Ok(LoweredVal::Scalar {
                op: self.call_buffer(Op::BlockingRun, slot, C(24), C(0), C(0)),
                ty: ResolvedTy::Int(IntKind::I64),
            });
        }
        if matches!(op, Op::FileReadAt | Op::FileWriteAt) {
            let [handle, offset, buf] = args else {
                return Err(err(
                    "core::fs_read_at/write_at expects (handle, offset, buf)",
                ));
            };
            let handle = self.int_expr(&handle.expr)?;
            let offset = self.int_expr(&offset.expr)?;
            let (ty, ptr, len, _) = self.view_parts(&buf.expr)?;
            if op.writes() {
                if buf.mode != ParamMode::Mut || ty != ResolvedTy::Bytes {
                    return Err(err("runtime destination requires mut Bytes"));
                }
            } else if !matches!(ty, ResolvedTy::Bytes | ResolvedTy::Str) {
                return Err(err("runtime input requires Str or Bytes"));
            }
            self.call_buffer(Op::FileOffset, ptr.clone(), C(0), offset, C(0));
            return Ok(LoweredVal::Scalar {
                op: self.call_buffer(op, ptr, len, handle, C(0)),
                ty: ResolvedTy::Int(IntKind::I64),
            });
        }
        let mut staged = None;
        let (buf, arg, owner) = match (op, args) {
            (Op::FileReadAsync, [path, timeout_ms, buf]) => {
                let (ty, ptr, len, _) = self.view_parts(&path.expr)?;
                if ty != ResolvedTy::Str {
                    return Err(err("core::fs_read_async path requires Str"));
                }
                staged = Some((Op::FileTarget, ptr, len));
                (buf, self.int_expr(&timeout_ms.expr)?, C(0))
            }
            (
                Op::EnvSet
                | Op::FileRename
                | Op::FileReadDir
                | Op::DirIdentity
                | Op::FileMetadata
                | Op::FileSymlinkMetadata
                | Op::FileSymlink
                | Op::FileHardLink
                | Op::FileReadLink
                | Op::FileCanonicalize
                | Op::FileCopy,
                [first, second],
            ) => {
                let (ty, ptr, len, _) = self.view_parts(&first.expr)?;
                if ty != ResolvedTy::Str {
                    return Err(err("runtime key or path requires Str"));
                }
                let first_op = if op == Op::EnvSet {
                    Op::EnvKey
                } else {
                    Op::FileTarget
                };
                staged = Some((first_op, ptr, len));
                (second, C(0), C(0))
            }
            (Op::DirOpenBounded, [pool, path, count, entry_buf]) => {
                let (ty, ptr, len, _) = self.view_parts(&path.expr)?;
                if ty != ResolvedTy::Str {
                    return Err(err("directory path requires Str"));
                }
                staged = Some((Op::FileTarget, ptr, len));
                (
                    entry_buf,
                    self.int_expr(&count.expr)?,
                    self.resource_owner(pool)?,
                )
            }
            (
                Op::FileExists
                | Op::FileIsFile
                | Op::FileIsDir
                | Op::FileIsSymlink
                | Op::FileMkdir
                | Op::FileMkdirAll
                | Op::FileRemoveFile
                | Op::FileRemoveDir
                | Op::FileRemoveDirAll,
                [b],
            ) => (b, C(0), C(0)),
            (
                Op::FileOpen
                | Op::FileCreate
                | Op::TempCreate
                | Op::FileAppend
                | Op::DirOpen
                | Op::NetUnixListen
                | Op::NetUnixConnect
                | Op::NetListen
                | Op::NetUdpBind
                | Op::Sha256Init
                | Op::Sha384Init
                | Op::Sha512Init
                | Op::Ed25519Generate
                | Op::Ed25519FromSeed
                | Op::EcdsaP256Generate
                | Op::EcdsaP256FromBytes
                | Op::EcdsaP384Generate
                | Op::EcdsaP384FromBytes
                | Op::X25519Generate
                | Op::X25519FromBytes
                | Op::MlDsa65Generate
                | Op::MlDsa65FromSeed
                | Op::MlDsa87Generate
                | Op::MlDsa87FromSeed
                | Op::SecretFromBytes
                | Op::ProcessSpawn,
                [p, b],
            ) => (b, C(0), self.resource_owner(p)?),
            (
                Op::FileOpenWith
                | Op::NetListenOpts
                | Op::NetUdpBindOpts
                | Op::NetAccept
                | Op::NetConnect
                | Op::TlsSystem
                | Op::TlsRoot
                | Op::TlsMutualRoot
                | Op::TlsMutualRootFile
                | Op::TlsPrepareListener
                | Op::TlsAccept
                | Op::TlsAcceptRaw
                | Op::ZstdEncode
                | Op::ZstdDecode
                | Op::BrotliEncode
                | Op::BrotliDecode
                | Op::SecretGenerate,
                [p, b, a],
            ) => (b, self.int_expr(&a.expr)?, self.resource_owner(p)?),
            (_, [b, a]) => (b, self.int_expr(&a.expr)?, C(0)),
            _ => return Err(err("invalid runtime buffer operation")),
        };
        let (ty, ptr, len, _) = self.view_parts(&buf.expr)?;
        if op.writes() {
            if buf.mode != ParamMode::Mut || ty != ResolvedTy::Bytes {
                return Err(err("runtime destination requires mut Bytes"));
            }
        } else if !matches!(ty, ResolvedTy::Bytes | ResolvedTy::Str) {
            return Err(err("runtime input requires Str or Bytes"));
        }
        // Evaluate both views before staging a path. No user code or scheduler yield can
        // interleave the two runtime calls, even when an argument itself performs I/O.
        if let Some((first_op, first, len)) = staged {
            self.call_buffer(first_op, first, len, C(0), C(0));
        }
        Ok(LoweredVal::Scalar {
            op: self.call_buffer(op, ptr, len, arg, owner),
            ty: ResolvedTy::Int(IntKind::I64),
        })
    }

    pub(super) fn call_buffer(
        &mut self,
        op: Op,
        ptr: String,
        len: MirOperand,
        arg: MirOperand,
        owner: MirOperand,
    ) -> MirOperand {
        let mut params = vec![
            (C(op as i64), MirType::I64),
            (Local(ptr), MirType::PtrI64),
            (len, MirType::I64),
            (arg, MirType::I64),
        ];
        if !op.writes() {
            params.push((owner, MirType::PtrI64));
        }
        self.suspendable_call(op, Subsystem::symbol_for(op), params)
    }
    pub(super) fn key_bytes(
        &mut self,
        k: &CallArg,
        i: Option<&CallArg>,
    ) -> Result<LoweredVal, LowerError> {
        let val = self.lower_expr(&k.expr, None)?;
        let result = match val {
            LoweredVal::Scalar {
                op,
                ty: ResolvedTy::Int(kind),
            } => {
                let width = match kind {
                    IntKind::U8 | IntKind::I8 | IntKind::Bool => 1,
                    IntKind::U16 | IntKind::I16 => 2,
                    IntKind::I32 | IntKind::U32 => 4,
                    _ => 8,
                };
                if let Some(i) = i {
                    let idx = self.int_expr(&i.expr)?;
                    let lane = self.math(MirBinOp::BitAnd, idx.clone(), C(7));
                    let shift = self.math(MirBinOp::Mul, lane, C(8));
                    let raw = self.math(MirBinOp::UShr, op, shift);
                    let b = self.math(MirBinOp::BitAnd, raw, C(255));
                    let lo = self.compare(idx.clone(), MirCmp::Lt, C(0));
                    let hi = self.compare(idx, MirCmp::Ge, C(width));
                    let invalid = self.math(MirBinOp::BitOr, lo, hi);
                    let mask = self.math(MirBinOp::Sub, C(0), invalid);
                    self.math(MirBinOp::BitOr, b, mask)
                } else {
                    C(width)
                }
            }
            v if matches!(v.ty(), ResolvedTy::Str | ResolvedTy::StrLit) => {
                let (ty, data, len, width) = self.parts(v)?;
                if let Some(i) = i {
                    return self.octet_at(ty, data, len, width, i);
                }
                len
            }
            _ => return Err(err("hash keys must be integers, bool or immutable Str")),
        };
        Ok(LoweredVal::Scalar {
            op: result,
            ty: ResolvedTy::Int(IntKind::I64),
        })
    }
}
