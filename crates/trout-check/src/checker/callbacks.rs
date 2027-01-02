//! Closure arguments get their parameter types from the function they are passed to, and a
//! type parameter can come from what a closure returns.
use super::*;

/// The function type of a callback parameter.
fn callback(ty: &TypeExpr) -> Option<(&[TypeExpr], &[ParamMode], Option<&TypeExpr>)> {
    match &ty.kind {
        TypeKind::Fn {
            params, modes, ret, ..
        } => Some((params, modes, ret.as_deref())),
        _ => None,
    }
}

fn callback_param(p: &Param) -> Option<(&str, &TypeExpr)> {
    match p {
        Param::Named {
            name,
            ty: ParamType::Type(t),
            ..
        } if callback(t).is_some() => Some((name, t)),
        _ => None,
    }
}

/// How each callback parameter of a function passes its own arguments.
pub(super) fn modes(params: &[Param]) -> BTreeMap<String, Vec<ParamMode>> {
    params
        .iter()
        .filter_map(callback_param)
        .filter_map(|(name, t)| Some((name.to_owned(), callback(t)?.1.to_vec())))
        .collect()
}

/// The parts of a callback's type, to see which type parameters it mentions.
pub(super) fn shape(ty: &TypeExpr) -> Option<ValueType> {
    let (params, _, ret) = callback(ty)?;
    Some(ValueType {
        name: "fn".into(),
        args: params
            .iter()
            .chain(ret)
            .filter_map(|t| ValueType::from_ast(t, &BTreeMap::new()))
            .collect(),
    })
}

impl CallChecker<'_> {
    /// Checks the callee and the plain arguments first, then each closure with what they say
    /// about its parameters.
    pub(super) fn call_with_closures(&mut self, callee: &mut Expr, args: &mut [CallArg]) {
        use visit::VisitMut;
        let closure = |a: &CallArg| matches!(a.expr.kind, ExprKind::Closure { .. });
        self.expr(callee);
        for a in args.iter_mut().filter(|a| !closure(a)) {
            self.expr(&mut a.expr);
        }
        self.type_closures(callee, args);
        for a in args.iter_mut().filter(|a| closure(a)) {
            self.expr(&mut a.expr);
        }
    }

    fn type_closures(&mut self, callee: &Expr, args: &[CallArg]) {
        let (target, explicit) = match &callee.kind {
            ExprKind::Bracket { target, items } => (target.as_ref(), items.as_slice()),
            _ => (callee, &[][..]),
        };
        let mut receiver = None;
        let decl = match &target.kind {
            ExprKind::Ident(n) if !self.locals.contains_key(n) => self.index.functions.get(n),
            ExprKind::Path(p) => {
                use crate::callable_keys::Resolution;
                let path = p.display_str().replace('.', "::");
                match self.index.names.resolve(&path) {
                    Resolution::Free(key) | Resolution::Path(key) => self
                        .index
                        .statics
                        .get(key)
                        .or_else(|| self.index.functions.get(key)),
                    _ => None,
                }
            }
            ExprKind::Field { target, name } => {
                receiver = self.types.get(&target.span);
                receiver.and_then(|r| self.index.functions.get(&format!("{}::{name}", r.name)))
            }
            _ => None,
        };
        let Some(decl) = decl else { return };
        let explicit: Option<Vec<_>> = explicit
            .iter()
            .filter_map(|item| match item {
                BracketItem::Type(t) => Some(ValueType::from_ast(t, &BTreeMap::new())),
                BracketItem::Expr(Expr {
                    kind: ExprKind::Ident(n),
                    ..
                }) => Some(Some(ValueType::named(n))),
                BracketItem::Effect(_) => None,
                BracketItem::Expr(_) => Some(None),
            })
            .collect();
        // Anything inconsistent is reported when the call itself is checked.
        let Some(Ok(mut bindings)) =
            explicit.map(|e| explicit_bindings("", decl.sig.declared_generics(), &e))
        else {
            return;
        };
        let generics = &decl.sig.generics;
        let params = &decl.sig.params[usize::from(receiver.is_some())..];
        let mut known = Vec::new();
        if let (Some(formal), Some(actual)) = (&decl.receiver, receiver) {
            known.push((formal, actual));
        }
        for (p, a) in params.iter().zip(args) {
            if let Param::Named {
                ty: ParamType::Type(formal),
                ..
            } = p
                && let Some(actual) = self.types.get(&a.expr.span)
            {
                known.push((formal, actual));
            }
        }
        for (formal, actual) in known {
            if infer_type_arguments(formal, actual, generics, &mut bindings, ValueType::children)
                .is_err()
            {
                return;
            }
        }
        for (p, a) in params.iter().zip(args) {
            if let Some((_, t)) = callback_param(p)
                && let Some((params, ..)) = callback(t)
                && matches!(a.expr.kind, ExprKind::Closure { .. })
            {
                let types = params
                    .iter()
                    .map(|t| {
                        let pattern = ValueType::from_ast(t, &BTreeMap::new())?;
                        let open = generics
                            .iter()
                            .any(|g| !bindings.contains_key(&g.name) && pattern.contains(&g.name));
                        (!open).then(|| ValueType::from_ast(t, &bindings)).flatten()
                    })
                    .collect();
                self.closure_params.insert(a.expr.span, types);
            }
        }
    }

    /// Binds the type parameters in the result of a callback to what `arg` returns.
    pub(super) fn infer_callback_result(
        &self,
        formal: &TypeExpr,
        arg: &Expr,
        generics: &[GenericParam],
        bindings: &mut BTreeMap<String, ValueType>,
    ) {
        let ExprKind::Closure { body, .. } = &arg.kind else {
            return;
        };
        if let Some((_, _, Some(ret))) = callback(formal)
            && let Some(actual) = self.types.get(&body.span)
        {
            let mut inferred = bindings.clone();
            // Lowering sees every branch of the body and has the last word on a conflict.
            if infer_type_arguments(ret, actual, generics, &mut inferred, ValueType::children)
                .is_ok()
            {
                *bindings = inferred;
            }
        }
    }

    /// A call of a callback parameter passes `mut` exactly where its type says so.
    pub(super) fn check_callback_call(&self, name: &str, args: &[CallArg]) -> Result<(), String> {
        let is_callback = matches!(self.locals.get(name), Some(Some(t)) if t.name == "fn");
        let Some(modes) = self.callback_modes.get(name).filter(|_| is_callback) else {
            return Ok(());
        };
        for (i, (mode, arg)) in modes.iter().zip(args).enumerate() {
            let position = i + 1;
            match (*mode == ParamMode::Mut, arg.mode == ParamMode::Mut) {
                (true, false) => {
                    return Err(format!(
                        "argument {position} of `{name}` must be passed as `mut`"
                    ));
                }
                (false, true) => {
                    return Err(format!("argument {position} of `{name}` isn't `mut`"));
                }
                _ => {}
            }
        }
        Ok(())
    }
}
