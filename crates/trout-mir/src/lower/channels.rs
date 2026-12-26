//! Messages remain in the ring after the sender returns. A shallow copy of a
//! borrowed payload would require a relational lifetime on both the value and
//! the shared ring, including across higher-order calls and handle aliases.
use super::*;

impl WorkspaceIndex {
    fn channel_message(&self, ty: &ResolvedTy) -> Result<bool, LowerError> {
        match ty {
            ResolvedTy::Unit
            | ResolvedTy::Int(_)
            | ResolvedTy::F64
            | ResolvedTy::StrLit
            | ResolvedTy::Str
            | ResolvedTy::Bytes => Ok(true),
            ResolvedTy::Struct { name, type_args }
                if !trout_check::linear_handle(name) && !trout_check::thread_handle(name) =>
            {
                for (_, field, _) in self.struct_fields(name, type_args)? {
                    if !self.channel_message(&field)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            ResolvedTy::Enum { name, type_args } => {
                for (_, _, fields) in self.enum_variants(name, type_args)? {
                    for field in fields {
                        if !self.channel_message(&field)? {
                            return Ok(false);
                        }
                    }
                }
                Ok(true)
            }
            ResolvedTy::Tuple(fields) => {
                for field in fields {
                    if !self.channel_message(field)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}

fn static_message(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::StringLit(_)
        | ExprKind::IntLit(_)
        | ExprKind::FloatLit(_)
        | ExprKind::BoolLit(_) => true,
        ExprKind::Grouped(x) => static_message(x),
        ExprKind::Tuple(items) => items.iter().all(static_message),
        ExprKind::StructLit { fields, .. } => fields.iter().all(|f| static_message(&f.value)),
        _ => false,
    }
}

impl FnLowerer<'_> {
    pub(super) fn check_channel_call(
        &self,
        function: &str,
        args: &[CallArg],
        message: &ResolvedTy,
    ) -> Result<(), LowerError> {
        if !self.index.channel_message(message)? {
            return Err(err(
                "channel messages cannot contain linear handles, pools, or borrowed storage",
            ));
        }
        if matches!(function, "send" | "try_send")
            && self.index.contains_view(message)
            && !args.first().is_some_and(|a| static_message(&a.expr))
        {
            return Err(err(
                "channel message may outlive its backing storage; send a static literal or a value without views",
            ));
        }
        Ok(())
    }
}
