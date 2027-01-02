//! Resolve the scalar types used by the integer proof model at each concrete call.
use super::*;

/// The spec behind `dyn Spec` or `Box[dyn Spec]`, spelled `dyn Spec`.
fn dyn_type(t: &TypeExpr) -> Option<String> {
    match &t.kind {
        TypeKind::Dyn(path) => Some(format!("dyn {}", path.display_str())),
        TypeKind::Named { path, args, .. } if path.owner_key() == "Box" => match args.as_slice() {
            [TypeArg::Type(inner)] => dyn_type(inner),
            _ => None,
        },
        _ => None,
    }
}

/// How a value of type `t` finds its methods when its own type is not known. A type
/// parameter is spelled like `dyn`, with every spec that bounds it.
pub(super) fn spec_type(t: &TypeExpr, generics: &[GenericParam]) -> Option<String> {
    if let TypeKind::Named { path, .. } = &t.kind
        && let Some(g) = generics.iter().find(|g| path.owner_key() == g.name)
    {
        let bounds: Vec<_> = g.bounds.iter().map(Path::display_str).collect();
        return (!bounds.is_empty()).then(|| format!("dyn {}", bounds.join("+")));
    }
    dyn_type(t)
}

fn simple_type(t: &TypeExpr) -> Option<std::borrow::Cow<'_, str>> {
    if let Some(ty) = dyn_type(t) {
        return Some(ty.into());
    }
    match &t.kind {
        TypeKind::Named { path, .. } => Some(path.owner_key()),
        _ => None,
    }
}

fn type_argument(item: &BracketItem) -> Option<std::borrow::Cow<'_, str>> {
    match item {
        BracketItem::Type(t) => simple_type(t),
        BracketItem::Expr(Expr {
            kind: ExprKind::Ident(n),
            ..
        }) => Some(n.as_str().into()),
        _ => None,
    }
}

pub(crate) fn call_target(callee: &Expr) -> (&Expr, &[BracketItem]) {
    match &callee.kind {
        ExprKind::Grouped(inner) => call_target(inner),
        ExprKind::Bracket { target, items } => (call_target(target).0, items),
        _ => (callee, &[]),
    }
}

/// Only an exact forwarding closure is equivalent to a function reference.
pub(in crate::vc_gen) fn forwarded_target(value: &Expr) -> Option<&Expr> {
    let ExprKind::Closure { params, body, .. } = &unwrap_grouped(value).kind else {
        return None;
    };
    let ExprKind::Call { callee, args } = &unwrap_grouped(body).kind else {
        return None;
    };
    if args.len() != params.len()
        || !args.iter().zip(params).all(|(arg, p)| {
            arg.mode == ParamMode::In && matches!(&arg.expr.kind, ExprKind::Ident(n) if n == p)
        })
        || params.contains(&direct_call_name(callee)?)
    {
        return None;
    }
    Some(callee)
}

impl<'a> Engine<'a> {
    /// The method that `value.name(...)` runs, or the contract that stands for it.
    pub(super) fn method(&self, ty: &str, name: &str) -> Option<Callee<'a>> {
        match ty.strip_prefix("dyn ") {
            Some(specs) => self.declared(specs.split('+'), name),
            None => self.callees.method(&format!("{ty}::{name}")).copied(),
        }
    }

    /// `A::make`, where `A` is a type parameter of the function being verified.
    pub(super) fn bounded_static(&self, target: &Expr) -> Option<Callee<'a>> {
        let ExprKind::Path(path) = &unwrap_grouped(target).kind else {
            return None;
        };
        let [owner, name] = path.segments.as_slice() else {
            return None;
        };
        // An inlined body has type parameters of its own.
        if self.depth != 0 {
            return None;
        }
        let parameter = self
            .decl
            .sig
            .generics
            .iter()
            .find(|g| g.name == owner.name)?;
        let bounds: Vec<_> = parameter.bounds.iter().map(Path::display_str).collect();
        self.declared(bounds.iter().map(String::as_str), &name.name)
    }

    fn declared<'s>(&self, specs: impl Iterator<Item = &'s str>, name: &str) -> Option<Callee<'a>> {
        let mut found = specs.filter_map(|spec| self.callees.spec_member(spec, name));
        let member = *found.next()?;
        found.next().is_none().then_some(member)
    }

    // Resolve only function-valued expressions that have no work left to
    // execute. In particular, never skip a factory's own entry requirements.
    pub(super) fn known_function(&self, s: &State, value: &Expr) -> Option<String> {
        let name = match &unwrap_grouped(value).kind {
            ExprKind::Block(b) if b.stmts.is_empty() => {
                return self.known_function(s, b.tail.as_deref()?);
            }
            ExprKind::If {
                cond,
                then_branch,
                else_branch,
            } => {
                let chosen = match &unwrap_grouped(cond).kind {
                    ExprKind::BoolLit(true) if then_branch.stmts.is_empty() => {
                        then_branch.tail.as_deref()?
                    }
                    ExprKind::BoolLit(false) => else_branch.as_deref()?,
                    _ => return None,
                };
                return self.known_function(s, chosen);
            }
            ExprKind::Call { callee, args } if args.is_empty() => {
                let factory = self.callees.get(&s.call_name(callee)?)?;
                let body = factory.body?;
                if !factory.sig.params.is_empty()
                    || !factory.sig.effects.is_empty()
                    || !factory.sig.generics.is_empty()
                    || !factory.sig.contracts.is_empty()
                    || !factory.inline.is_empty()
                    || !body.stmts.is_empty()
                    || !matches!(factory.sig.ret_type.as_ref()?.kind, TypeKind::Fn { .. })
                {
                    return None;
                }
                // Resolve this name in the factory's scope, never via caller locals.
                let global = direct_call_name(body.tail.as_deref()?)?;
                self.callees.get(&global)?;
                return Some(global);
            }
            ExprKind::Closure { .. } => s.call_name(forwarded_target(value)?)?,
            _ => s.call_name(value)?,
        };
        if s.env.contains_key(&name) {
            return None;
        }
        self.callees.get(&name)?;
        Some(name)
    }

    pub(super) fn operand_type(&self, s: &State, e: &Expr) -> Option<String> {
        match &e.kind {
            ExprKind::IntLit(_) => Some("i64".into()),
            ExprKind::FloatLit(_) => Some("f64".into()),
            ExprKind::Ident(n) => s.types.get(n).cloned(),
            ExprKind::SelfRef => s.types.get("self").cloned(),
            ExprKind::Field { name, .. } if name == "len" => Some("i64".into()),
            ExprKind::Field { .. } => s.types.get(&expr_place_key(e)?).cloned(),
            ExprKind::Cast { ty, .. } => Some(simple_type(ty)?.into()),
            ExprKind::Grouped(x) | ExprKind::Unary { expr: x, .. } => self.operand_type(s, x),
            ExprKind::Binary { lhs, .. } => self.operand_type(s, lhs),
            ExprKind::Bracket { target, .. } => s
                .types
                .get(&format!("{}[]", expr_place_key(target)?))
                .cloned(),
            ExprKind::Call { callee, args } => {
                let (target, explicit) = call_target(callee);
                let f = match &target.kind {
                    ExprKind::Field { target, name } => {
                        self.method(&self.operand_type(s, target)?, name)?
                    }
                    _ => match self.bounded_static(target) {
                        Some(f) => f,
                        None => *self.callees.get(&s.call_name(target)?)?,
                    },
                };
                let ty = simple_type(f.sig.ret_type.as_ref()?)?;
                if !f.sig.generics.iter().any(|g| g.name == ty) {
                    return Some(ty.into());
                }
                self.substitutions(s, f.sig, explicit, args)?
                    .get(ty.as_ref())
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
                || (integer_limits(selected).is_none() && !self.is_object(selected))
            {
                return None;
            }
        }
        Some(map)
    }
    fn is_object(&self, ty: &str) -> bool {
        ty.starts_with("dyn ") || self.callees.record(ty).is_some()
    }

    /// Whether the contract of `f` means the same for these types as it did in the proof of
    /// `f`. That proof treats a parameter of type `T` as an integer.
    pub(super) fn proven_for(&self, sig: &FnSig, types: &Types) -> bool {
        let named = sig.params.iter().filter_map(|p| match p {
            Param::Named {
                ty: ParamType::Type(t),
                ..
            } => Some(t),
            _ => None,
        });
        named.chain(&sig.ret_type).all(|t| {
            simple_type(t).is_none_or(|ty| {
                !sig.generics.iter().any(|g| g.name == ty)
                    || types.get(ty.as_ref()).is_some_and(|ty| self.is_object(ty))
            })
        })
    }
}
