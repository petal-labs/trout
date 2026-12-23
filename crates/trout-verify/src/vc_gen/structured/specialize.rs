//! Resolve the scalar types used by the integer proof model at each concrete call.
use super::*;

fn simple_type(t: &TypeExpr) -> Option<&str> {
    match &t.kind {
        TypeKind::Named { path, .. } => Some(path.last_ident()),
        _ => None,
    }
}

fn type_argument(item: &BracketItem) -> Option<&str> {
    match item {
        BracketItem::Type(t) => simple_type(t),
        BracketItem::Expr(Expr {
            kind: ExprKind::Ident(n),
            ..
        }) => Some(n),
        _ => None,
    }
}

pub(super) fn call_target(callee: &Expr) -> (&Expr, &[BracketItem]) {
    match &callee.kind {
        ExprKind::Grouped(inner) => call_target(inner),
        ExprKind::Bracket { target, items } => (call_target(target).0, items),
        _ => (callee, &[]),
    }
}

impl Engine<'_> {
    pub(super) fn operand_type(&self, s: &State, e: &Expr) -> Option<String> {
        match &e.kind {
            ExprKind::IntLit(_) => Some("i64".into()),
            ExprKind::FloatLit(_) => Some("f64".into()),
            ExprKind::Ident(n) => s.types.get(n).cloned(),
            ExprKind::Field { name, .. } if name == "len" => Some("i64".into()),
            ExprKind::Cast { ty, .. } => Some(simple_type(ty)?.into()),
            ExprKind::Grouped(x) | ExprKind::Unary { expr: x, .. } => self.operand_type(s, x),
            ExprKind::Binary { lhs, .. } => self.operand_type(s, lhs),
            ExprKind::Bracket { target, .. } => s
                .types
                .get(&format!("{}[]", expr_place_key(target)?))
                .cloned(),
            ExprKind::Call { callee, args } => {
                let (target, explicit) = call_target(callee);
                let name = match &target.kind {
                    ExprKind::Ident(n) => n.clone(),
                    ExprKind::Field { target, name } => {
                        format!("{}::{name}", self.operand_type(s, target)?)
                    }
                    _ => return None,
                };
                let f = self.callees.get(&name)?;
                let ty = simple_type(f.sig.ret_type.as_ref()?)?;
                if !f.sig.generics.iter().any(|g| g.name == ty) {
                    return Some(ty.into());
                }
                self.substitutions(s, &f.sig, explicit, args)?
                    .get(ty)
                    .cloned()
            }
            _ => None,
        }
    }

    pub(super) fn substitutions(
        &self,
        s: &State,
        sig: &FnSig,
        explicit: &[BracketItem],
        args: &[CallArg],
    ) -> Option<Types> {
        let declared: Vec<_> = sig
            .declared_generics()
            .iter()
            .filter(|g| !g.is_effect)
            .collect();
        let params: Vec<_> = sig.generics.iter().filter(|g| !g.is_effect).collect();
        if !explicit.is_empty() && declared.len() != explicit.len() {
            return None;
        }
        let mut map = Types::new();
        for (g, t) in declared.iter().zip(explicit) {
            map.insert(g.name.clone(), type_argument(t)?.into());
        }
        let named = sig.params.iter().filter_map(|p| match p {
            Param::Named {
                ty: ParamType::Type(t),
                ..
            } => Some(t),
            _ => None,
        });
        for (param, arg) in named.zip(args) {
            let Some(formal) = simple_type(param) else {
                continue;
            };
            if !params.iter().any(|g| g.name == formal) {
                continue;
            }
            let actual = self.operand_type(s, &arg.expr)?;
            let selected = map.entry(formal.into()).or_insert_with(|| actual.clone());
            let literal = matches!(arg.expr.kind, ExprKind::IntLit(_));
            if (!literal && *selected != actual)
                || integer_range(&LinExpr::from_const(0), selected).is_none()
            {
                return None;
            }
        }
        Some(map)
    }
}
