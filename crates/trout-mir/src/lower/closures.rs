//! Synchronous closures use hidden parameters. All captures of the same scalar
//! share one caller-owned slot, so callbacks observe preceding writes in order.
use super::*;

#[derive(Debug, Clone)]
pub(super) struct Closure {
    pub(super) params: Vec<String>,
    pub(super) body: Expr,
    pub(super) captures: BTreeMap<String, VarBinding>,
}
impl FnLowerer<'_> {
    pub(super) fn capture(&self, params: &[String], body: &Expr) -> Closure {
        let mut captures = BTreeMap::new();
        trout_syntax::visit::expr(body, &mut |e| {
            if let ExprKind::Ident(n) = &e.kind
                && !params.contains(n)
                && let Some(b) = self.vars.get(n)
            {
                captures.insert(n.clone(), b.clone());
            }
        });
        Closure {
            params: params.to_vec(),
            body: body.clone(),
            captures,
        }
    }
    pub(super) fn pass_captures(
        &mut self,
        closures: &mut BTreeMap<String, Closure>,
        args: &[CallArg],
        params: &mut Vec<(MirOperand, MirType)>,
        writebacks: &mut Vec<(VarBinding, String)>,
    ) -> Result<usize, LowerError> {
        let mut slots = BTreeMap::new();
        let mut depth = 0;
        for (i, capture) in closures
            .values_mut()
            .flat_map(|c| c.captures.values_mut())
            .enumerate()
        {
            if args.iter().any(|a|a.mode!=ParamMode::In && matches!(&a.expr.kind,ExprKind::Ident(n) if self.vars.get(n).is_some_and(|v|v.mir_name==capture.mir_name))){
                return Err(err("a callback cannot capture an explicitly mutable or moved argument"));
            }
            depth = depth.max(self.regions.origin(&capture.mir_name));
            let param = if capture.ty.is_aggregate()
                || capture.is_ptr_to_scalar
                || capture.ty == ResolvedTy::StackPool
            {
                capture.mir_name.clone()
            } else if let Some(slot) = slots.get(&capture.mir_name) {
                String::clone(slot)
            } else {
                let slot = self.fresh_local("capture_slot", MirType::PtrI64);
                self.emit(MirStmt::StackAllocWords {
                    dst: slot.clone(),
                    words: 1,
                });
                let value = self.read_var(capture);
                self.store_val_into_words(&value, &slot, 0)?;
                writebacks.push((capture.clone(), slot.clone()));
                slots.insert(capture.mir_name.clone(), slot.clone());
                slot
            };
            capture.is_ptr_to_scalar =
                !capture.ty.is_aggregate() && capture.ty != ResolvedTy::StackPool;
            capture.mir_name = format!("capture.{i}");
            params.push((MirOperand::Local(param), MirType::PtrI64));
        }
        Ok(depth)
    }
}
