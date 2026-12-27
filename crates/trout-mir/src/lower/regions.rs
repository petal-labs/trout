//! A view carries the lexical depth of its shortest-lived backing store.
//! Zero denotes static data or storage supplied by the caller. At control-flow
//! joins the deepest possible origin wins, including inside aggregate payloads.
use super::*;

// These standard functions copy their result into their first argument's pool.
// Their bodies are checked with the other parameters scoped to the call.
pub(super) fn is_std_aead_copy(name: &str) -> bool {
    matches!(
        name,
        "std__crypto__chacha20_poly1305_seal"
            | "std__crypto__chacha20_poly1305_open"
            | "std__crypto__aes256_gcm_seal"
            | "std__crypto__aes256_gcm_open"
            | "std__crypto__hmac_sha256"
            | "std__crypto__hkdf_sha256_extract"
            | "std__crypto__hkdf_sha256_expand"
            | "std__crypto__hkdf_sha256"
            | "std__crypto__hmac_sha384"
            | "std__crypto__hmac_sha512"
            | "std__crypto__hkdf_sha512_extract"
            | "std__crypto__hkdf_sha512_expand"
            | "std__crypto__hkdf_sha512"
            | "std__crypto__argon2id_hash"
            | "std__crypto__ed25519_from_seed"
            | "std__crypto__ed25519_public_key"
            | "std__crypto__ed25519_sign"
            | "std__crypto__ecdsa_p256_from_bytes"
            | "std__crypto__ecdsa_p256_public_key"
            | "std__crypto__ecdsa_p256_sign"
            | "std__crypto__ecdsa_p384_from_bytes"
            | "std__crypto__ecdsa_p384_public_key"
            | "std__crypto__ecdsa_p384_sign"
            | "std__crypto__x25519_from_bytes"
            | "std__crypto__x25519_public_key"
            | "std__crypto__x25519_diffie_hellman"
            | "std__crypto__ml_dsa65_from_seed"
            | "std__crypto__ml_dsa65_public_key"
            | "std__crypto__ml_dsa65_sign"
            | "std__crypto__ml_dsa87_from_seed"
            | "std__crypto__ml_dsa87_public_key"
            | "std__crypto__ml_dsa87_sign"
            | "std__crypto__secret_from_bytes"
            | "std__crypto__secret_take_bytes"
            | "std__crypto__secret_expose"
    )
}

fn is_core_crypto_write(name: &str) -> bool {
    matches!(
        name,
        "core::hmac_sha256"
            | "core::hkdf_sha256_expand"
            | "core::hkdf_sha256"
            | "core::hmac_sha384"
            | "core::hmac_sha512"
            | "core::hkdf_sha512_expand"
            | "core::hkdf_sha512"
            | "core::argon2id_hash"
            | "core::ed25519_public_key"
            | "core::ed25519_sign"
            | "core::ecdsa_p256_public_key"
            | "core::ecdsa_p256_sign"
            | "core::ecdsa_p384_public_key"
            | "core::ecdsa_p384_sign"
            | "core::x25519_public_key"
            | "core::ml_dsa65_public_key"
            | "core::ml_dsa65_sign"
            | "core::ml_dsa87_public_key"
            | "core::ml_dsa87_sign"
            | "core::secret_expose"
    )
}

#[derive(Default)]
pub(super) struct Regions {
    pub(super) scopes: Vec<Option<String>>,
    pub(super) file_owners: Vec<Vec<(String, MirOperand)>>,
    origins: BTreeMap<String, usize>,
    pub(super) slots: BTreeMap<String, usize>,
    pub(super) expressions: BTreeMap<(usize, usize), usize>,
}

impl Regions {
    pub(super) fn origin(&self, local: &str) -> usize {
        self.origins.get(local).copied().unwrap_or(0)
    }

    pub(super) fn mark(&mut self, local: &str, depth: usize) {
        if depth > self.origin(local) {
            self.origins.insert(local.into(), depth);
        }
    }

    pub(super) fn check(depth: usize, destination: usize) -> Result<(), LowerError> {
        if depth > destination {
            Err(err("pool-backed value escapes its owner's lexical scope"))
        } else {
            Ok(())
        }
    }
}

impl WorkspaceIndex {
    pub(super) fn contains_view(&self, ty: &ResolvedTy) -> bool {
        match ty {
            ResolvedTy::Str
            | ResolvedTy::Bytes
            | ResolvedTy::Slice(_)
            | ResolvedTy::Chunk
            | ResolvedTy::StackPool
            | ResolvedTy::Pool { .. }
            | ResolvedTy::DynSpec(_) => true,
            ResolvedTy::Struct { name, .. }
                if trout_check::linear_handle(name) || trout_check::thread_handle(name) =>
            {
                true
            }
            ResolvedTy::Struct { name, type_args } => self
                .struct_fields(name, type_args)
                .is_ok_and(|fields| fields.iter().any(|(_, t, _)| self.contains_view(t))),
            ResolvedTy::Enum { name, type_args } => {
                self.enum_variants(name, type_args).is_ok_and(|vs| {
                    vs.iter()
                        .any(|(_, _, fields)| fields.iter().any(|t| self.contains_view(t)))
                })
            }
            ResolvedTy::Tuple(ts) => ts.iter().any(|t| self.contains_view(t)),
            _ => false,
        }
    }
}

impl FnLowerer<'_> {
    pub(super) fn value_region(&self, value: &LoweredVal) -> usize {
        match value {
            LoweredVal::AggregatePtr { ptr_local, ty } if self.index.contains_view(ty) => {
                self.regions.origin(ptr_local)
            }
            _ => 0,
        }
    }

    pub(super) fn expression_region(&self, e: &Expr) -> usize {
        match &e.kind {
            ExprKind::Ident(n) => self
                .vars
                .get(n)
                .map_or(0, |b| self.regions.origin(&b.mir_name)),
            ExprKind::Grouped(inner) | ExprKind::Field { target: inner, .. } => {
                self.expression_region(inner)
            }
            _ => self
                .regions
                .expressions
                .get(&(e.span.start, e.span.end))
                .copied()
                .unwrap_or(0),
        }
    }

    pub(super) fn record_region(&mut self, e: &Expr, v: &LoweredVal) -> Result<(), LowerError> {
        if let ExprKind::Call { callee, args } = &e.kind {
            self.check_argument_regions(callee, args)?;
        }
        let LoweredVal::AggregatePtr { ptr_local, ty } = v else {
            return Ok(());
        };
        if !self.index.contains_view(ty) {
            return Ok(());
        }
        let depth = match &e.kind {
            ExprKind::ArrayLit(es) if !es.is_empty() => self.regions.scopes.len(),
            ExprKind::Call { callee, args } => {
                let callee = match &callee.kind {
                    ExprKind::Bracket { target, .. } => target.as_ref(),
                    _ => callee,
                };
                match &callee.kind {
                    ExprKind::Path(p) if p.last_ident() == "fixed" => self.regions.scopes.len(),
                    ExprKind::Path(p)
                        if p.last_ident() == "try_reserve"
                            && self.index.owns_pool(&self.ret_ty)
                            && self.index.owns_pool(ty) =>
                    {
                        0
                    }
                    ExprKind::Path(p) if p.last_ident() == "try_reserve" => {
                        self.regions.scopes.len()
                    }
                    ExprKind::Ident(name) if is_std_aead_copy(name) => {
                        args.first().map_or(0, |a| self.expression_region(&a.expr))
                    }
                    ExprKind::Path(p)
                        if matches!(
                            p.last_ident(),
                            "from_bytes" | "from_str" | "try_alloc" | "format" | "build_text"
                        ) || matches!(
                            p.display_str().as_str(),
                            "core::chacha20_poly1305_seal"
                                | "core::chacha20_poly1305_open"
                                | "core::aes256_gcm_seal"
                                | "core::aes256_gcm_open"
                                | "core::x25519_diffie_hellman"
                        ) =>
                    {
                        args.first().map_or(0, |a| self.expression_region(&a.expr))
                    }
                    _ if self.index.owns_pool(ty) && !self.index.owns_pool(&self.ret_ty) => {
                        self.regions.scopes.len()
                    }
                    _ => args
                        .iter()
                        .map(|a| self.expression_region(&a.expr))
                        .chain(std::iter::once(self.expression_region(callee)))
                        .max()
                        .unwrap_or(0),
                }
            }
            ExprKind::Bracket { target, .. } => self.expression_region(target),
            _ => 0,
        }
        .max(self.value_region(v));
        self.regions.mark(ptr_local, depth);
        self.regions
            .expressions
            .insert((e.span.start, e.span.end), depth);
        Ok(())
    }

    fn check_argument_regions(&self, callee: &Expr, args: &[CallArg]) -> Result<(), LowerError> {
        let callee = match &callee.kind {
            ExprKind::Bracket { target, .. } => target.as_ref(),
            _ => callee,
        };
        if matches!(&callee.kind, ExprKind::Path(p) if is_core_crypto_write(p.display_str().as_str()))
        {
            return Ok(());
        }
        // A collection retains inserted elements; their backing stores must
        // survive for at least as long as the collection's own storage.
        if let ExprKind::Field { target, name } = &callee.kind
            && matches!(name.as_str(), "try_push" | "try_insert" | "try_push_slice")
            && matches!(
                self.peek_expr_resolved_ty(target),
                Some(ResolvedTy::Pool { .. })
            )
        {
            let dest = self.expression_region(target);
            for arg in args {
                if name != "try_push_slice"
                    || matches!(self.peek_expr_resolved_ty(&arg.expr), Some(ResolvedTy::Slice(t)) if self.index.contains_view(&t))
                {
                    Regions::check(self.expression_region(&arg.expr), dest)?;
                }
            }
        }
        // User functions with a mutable aggregate can retain views from other
        // arguments. A stack-pool parameter only allocates in the given region.
        for arg in args.iter().filter(|a| a.mode == ParamMode::Mut) {
            let Some(ty) = self.peek_expr_resolved_ty(&arg.expr) else {
                continue;
            };
            if !self.index.contains_view(&ty)
                || matches!(ty, ResolvedTy::StackPool | ResolvedTy::Chunk)
                || matches!(&ty,ResolvedTy::Struct{name,..} if trout_check::linear_handle(name))
            {
                continue;
            }
            let ExprKind::Ident(n) = &arg.expr.kind else {
                continue;
            };
            let binding = self
                .vars
                .get(n)
                .ok_or_else(|| err("missing mutable binding"))?;
            let dest = self
                .regions
                .slots
                .get(&binding.mir_name)
                .copied()
                .unwrap_or(0);
            for other in args {
                if other.span != arg.span {
                    Regions::check(self.expression_region(&other.expr), dest)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn records_resources(&self) -> bool {
        self.index
            .structs
            .keys()
            .any(|name| trout_check::linear_handle(name) || trout_check::thread_handle(name))
    }
    pub(super) fn own_stack_resources(&mut self, header: &str, cap: MirOperand) {
        if self.records_resources() {
            let base = self.resource_base(header);
            let extent = match cap {
                MirOperand::ConstI64(n) => MirOperand::ConstI64(n.max(1)),
                n => {
                    let empty = self.compare(n.clone(), MirCmp::Eq, MirOperand::ConstI64(0));
                    self.math(MirBinOp::Add, n, empty)
                }
            };
            self.regions
                .file_owners
                .last_mut()
                .unwrap()
                .push((base, extent));
        }
    }
    pub(super) fn drop_scopes_from(&mut self, depth: usize) {
        for i in (depth..self.regions.scopes.len()).rev() {
            if self.records_resources() {
                for (pool, extent) in self.regions.file_owners[i].clone().into_iter().rev() {
                    self.runtime_call(
                        "trout_rt_release_files",
                        MirType::Unit,
                        vec![
                            (MirOperand::Local(pool), MirType::PtrI64),
                            (extent, MirType::I64),
                        ],
                    );
                }
            }
            if let Some(owner) = self.regions.scopes[i].clone() {
                self.emit(MirStmt::Call {
                    dst: None,
                    callee: "trout_rt_vm_drop".into(),
                    args: vec![(MirOperand::Local(owner), MirType::PtrI64)],
                });
            }
        }
    }
}
