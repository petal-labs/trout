//! A linear handle has one owner. Passing it by value transfers ownership, while a
//! borrowed function parameter can only be reborrowed.
use crate::checker::{CallableSigs, CheckDiagnostic, named};
use std::collections::BTreeMap;
use trout_syntax::{ast::*, span::Span};
#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Owned,
    OwnedGroup,
    Borrowed,
    BorrowedGroup,
    Moved,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lin {
    None,
    Handle,
    Group,
}
impl Lin {
    fn is_linear(self) -> bool {
        self != Lin::None
    }
    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Lin::Handle, _) | (_, Lin::Handle) => Lin::Handle,
            (Lin::Group, _) | (_, Lin::Group) => Lin::Group,
            (Lin::None, Lin::None) => Lin::None,
        }
    }
}
type Locals = BTreeMap<String, State>;

/// The names whose state differs, as the end of a message.
fn changed(after: &Locals, before: &Locals) -> String {
    let names: Vec<_> = after
        .iter()
        .filter(|(name, state)| before.get(*name).is_some_and(|old| old != *state))
        .map(|(name, _)| format!("`{name}`"))
        .collect();
    if names.is_empty() {
        return String::new();
    }
    format!(": {}", names.join(", "))
}

thread_local! {
    /// `@linear` structs declared by the file being checked: user-defined foreign handles.
    static USER_LINEAR: std::cell::RefCell<std::collections::BTreeSet<String>> = const {
        std::cell::RefCell::new(std::collections::BTreeSet::new())
    };
}

fn user_linear(name: &str) -> bool {
    USER_LINEAR.with(|s| s.borrow().contains(name))
}

fn load_user_linear(file: &SourceFile) {
    let names = file
        .items
        .iter()
        .filter(|i| i.attrs.iter().any(|a| a.name == "linear"))
        .filter_map(|i| match &i.kind {
            TopItemKind::Struct(s) => Some(s.name.clone()),
            _ => None,
        })
        .collect();
    USER_LINEAR.with(|s| *s.borrow_mut() = names);
}

pub fn linear_handle(name: &str) -> bool {
    matches!(
        name,
        "std__crypto__Sha256"
            | "std__crypto__Sha384"
            | "std__crypto__Sha512"
            | "std__crypto__Ed25519SigningKey"
            | "std__crypto__EcdsaP256SigningKey"
            | "std__crypto__EcdsaP384SigningKey"
            | "std__crypto__X25519SecretKey"
            | "std__crypto__MlDsa65SigningKey"
            | "std__crypto__MlDsa87SigningKey"
            | "std__crypto__SecretBytes"
            | "std__compress__Encoder"
            | "std__compress__Decoder"
            | "std__fs__File"
            | "std__fs__Mmap"
            | "std__fs__TempFile"
            | "std__fs__Dir"
            | "std__process__Child"
            | "std__process__ChildStdin"
            | "std__process__ChildStdout"
            | "std__process__ChildStderr"
            | "std__net__TcpListener"
            | "std__net__TcpStream"
            | "std__net__UnixListener"
            | "std__net__UnixStream"
            | "std__net__UdpSocket"
            | "std__tls__TlsStream"
            | "std__tls__TlsListener"
            | "std__task__Permit"
            | "std__task__TaskGroup"
            | "std__task__Executor"
    )
}
fn resource_kind(t: &TypeExpr) -> Lin {
    match &t.kind {
        TypeKind::Named { path, args, .. } => {
            if path.last_ident() == "std__task__TaskGroup" {
                Lin::Group
            } else if linear_handle(path.last_ident()) || user_linear(path.last_ident()) {
                Lin::Handle
            } else {
                args.iter().fold(Lin::None, |acc, a| match a {
                    TypeArg::Type(inner) => acc.merge(resource_kind(inner)),
                    _ => acc,
                })
            }
        }
        TypeKind::Tuple(es) => es
            .iter()
            .fold(Lin::None, |acc, e| acc.merge(resource_kind(e))),
        TypeKind::Array { elem, .. } => resource_kind(elem),
        _ => Lin::None,
    }
}
fn resource(t: &TypeExpr) -> bool {
    resource_kind(t).is_linear()
}
fn type_mentions_generic(t: &TypeExpr, name: &str) -> bool {
    match &t.kind {
        TypeKind::Named { path, args, .. } => {
            (path.segments.len() == 1 && path.last_ident() == name)
                || args.iter().any(
                    |a| matches!(a, TypeArg::Type(inner) if type_mentions_generic(inner, name)),
                )
        }
        TypeKind::Tuple(es) => es.iter().any(|e| type_mentions_generic(e, name)),
        TypeKind::Array { elem, .. } => type_mentions_generic(elem, name),
        _ => false,
    }
}
struct Check<'a> {
    sigs: &'a CallableSigs,
    symbol: &'a str,
    io_library: bool,
    mapping_library: bool,
    crypto_library: bool,
    compression_library: bool,
    process_library: bool,
    signal_library: bool,
    thread_library: bool,
    task_library: bool,
    scope: Option<String>,
    /// The last evaluated call or literal produced a user `@linear` handle.
    last_user: bool,
    /// Locals that own a user `@linear` handle and must be released before they go out of scope.
    user_owned: std::collections::BTreeSet<String>,
    out: &'a mut Vec<CheckDiagnostic>,
}
pub(super) fn check(
    d: &FnDecl,
    file: &SourceFile,
    sigs: &CallableSigs,
    out: &mut Vec<CheckDiagnostic>,
) {
    let module = file.std_module.as_deref();
    load_user_linear(file);
    let mut locals = Locals::new();
    let user_owned = std::collections::BTreeSet::new();
    for p in &d.sig.params {
        if let Param::Named {
            name,
            mode,
            ty: ParamType::Type(t),
            ..
        } = p
        {
            let kind = resource_kind(t);
            if kind.is_linear() {
                locals.insert(
                    name.clone(),
                    match (*mode == ParamMode::Move, kind) {
                        (true, Lin::Group) => State::OwnedGroup,
                        (true, _) => State::Owned,
                        (false, Lin::Group) => State::BorrowedGroup,
                        (false, _) => State::Borrowed,
                    },
                );
            }
        }
    }
    Check {
        sigs,
        symbol: &d.sig.name,
        scope: None,
        last_user: false,
        user_owned,
        io_library: matches!(module, Some("std::fs" | "std::net" | "std::tls")),
        mapping_library: file.bundled_std && module == Some("std::fs"),
        compression_library: file.bundled_std && module == Some("std::compress"),
        crypto_library: module == Some("std::crypto"),
        process_library: file.bundled_std && module == Some("std::process"),
        thread_library: file.bundled_std && module == Some("std::thread"),
        signal_library: file.bundled_std && module == Some("std::signal"),
        task_library: file.bundled_std && module == Some("std::task"),
        out,
    }
    .block(&d.body, &mut locals, true);
}

fn type_is_user_linear(t: &TypeExpr) -> bool {
    matches!(&t.kind, TypeKind::Named { path, .. } if user_linear(path.last_ident()))
}
fn bind(p: &Pattern, kind: Lin, locals: &mut Locals) {
    match p {
        Pattern::Ident(n, _) | Pattern::MutIdent(n, _) => match kind {
            Lin::Handle => {
                locals.insert(n.clone(), State::Owned);
            }
            Lin::Group => {
                locals.insert(n.clone(), State::OwnedGroup);
            }
            Lin::None => {
                locals.remove(n);
            }
        },
        Pattern::Tuple(ps, _) | Pattern::Variant { args: ps, .. } => {
            for p in ps {
                bind(p, kind, locals);
            }
        }
        _ => {}
    }
}
fn join(before: &mut Locals, after: &Locals) {
    for (n, v) in before {
        if after.get(n) == Some(&State::Moved) {
            *v = State::Moved;
        }
    }
}
impl Check<'_> {
    fn process_primitive(&mut self, e: &Expr) {
        match &e.kind {
            ExprKind::Grouped(inner) | ExprKind::Bracket { target: inner, .. } => {
                self.process_primitive(inner)
            }
            ExprKind::Path(p)
                if p.display_str().starts_with("core::compression_")
                    && !self.compression_library =>
            {
                self.fail(
                    e.span,
                    "compression handles must be accessed through std::compress",
                )
            }
            ExprKind::Path(p)
                if p.display_str().starts_with("core::thread_") && !self.thread_library =>
            {
                self.fail(
                    e.span,
                    "thread intrinsics must be accessed through std::thread",
                )
            }
            ExprKind::Path(p)
                if (p.display_str().starts_with("core::executor_")
                    || p.display_str().starts_with("core::coop_")
                    || p.display_str().starts_with("core::blocking_"))
                    && !self.task_library =>
            {
                self.fail(
                    e.span,
                    "executor intrinsics must be accessed through std::task",
                )
            }
            ExprKind::Path(p)
                if p.display_str().starts_with("core::process_") && !self.process_library =>
            {
                self.fail(
                    e.span,
                    "process operations must be accessed through std::process",
                )
            }
            ExprKind::Path(p)
                if p.display_str().starts_with("core::signal_") && !self.signal_library =>
            {
                self.fail(
                    e.span,
                    "signal operations must be accessed through std::signal",
                )
            }
            _ => {}
        }
    }
    fn fail(&mut self, span: Span, msg: &str) {
        self.out.push(CheckDiagnostic {
            file: None,
            code: "E0320",
            severity: "error",
            symbol: self.symbol.into(),
            message: msg.into(),
            span,
        });
    }
    fn block(&mut self, b: &Block, locals: &mut Locals, take: bool) -> Lin {
        let mut env = locals.clone();
        for s in &b.stmts {
            match &s.kind {
                StmtKind::Let {
                    pattern, ty, value, ..
                } => {
                    self.last_user = false;
                    let r = self.expr(value, &mut env, true);
                    let ty_kind = ty.as_ref().map(resource_kind).unwrap_or(Lin::None);
                    if let Pattern::Ident(n, _) | Pattern::MutIdent(n, _) = pattern {
                        if r == Lin::Handle
                            && (self.last_user || ty.as_ref().is_some_and(type_is_user_linear))
                        {
                            self.user_owned.insert(n.clone());
                        } else {
                            self.user_owned.remove(n);
                        }
                    }
                    bind(pattern, r.merge(ty_kind), &mut env);
                }
                StmtKind::Assign { target, value, .. } => {
                    self.expr(target, &mut env, false);
                    self.expr(value, &mut env, true);
                }
                StmtKind::Pool { value, .. } | StmtKind::Expr(value) => {
                    self.expr(value, &mut env, false);
                }
            }
        }
        let r = b
            .tail
            .as_ref()
            .map(|e| self.expr(e, &mut env, take))
            .unwrap_or(Lin::None);
        let leaked: Vec<String> = self
            .user_owned
            .iter()
            .filter(|n| !locals.contains_key(*n) && env.get(*n) == Some(&State::Owned))
            .cloned()
            .collect();
        for name in leaked {
            self.user_owned.remove(&name);
            self.fail(b.span, &format!("linear handle `{name}` is never released"));
        }
        join(locals, &env);
        r
    }
    fn expr(&mut self, e: &Expr, env: &mut Locals, take: bool) -> Lin {
        match &e.kind {
            ExprKind::Path(_) => self.process_primitive(e),
            ExprKind::Ident(n) => {
                if let Some(s) = env.get_mut(n) {
                    let kind = match *s {
                        State::OwnedGroup | State::BorrowedGroup => Lin::Group,
                        State::Owned | State::Borrowed | State::Moved => Lin::Handle,
                    };
                    if *s == State::Moved {
                        self.fail(
                            e.span,
                            &format!("use after move of a linear handle{}", named(e)),
                        );
                    } else if take && matches!(*s, State::Borrowed | State::BorrowedGroup) {
                        self.fail(
                            e.span,
                            &format!("cannot move a borrowed handle{}", named(e)),
                        );
                    } else if take {
                        *s = State::Moved;
                    }
                    return kind;
                }
            }
            ExprKind::AsyncScope {
                scope_var, body, ..
            } => {
                let previous = self.scope.replace(scope_var.clone());
                let result = self.block(body, env, take);
                self.scope = previous;
                return result;
            }
            ExprKind::Call { callee, args } => {
                let call_base = match &callee.kind {
                    ExprKind::Bracket { target, .. } => target.as_ref(),
                    _ => callee,
                };
                if let ExprKind::Field { target, name } = &call_base.kind
                    && matches!(&target.kind, ExprKind::Ident(s) if Some(s) == self.scope.as_ref())
                    && matches!(
                        name.as_str(),
                        "spawn"
                            | "try_join"
                            | "race"
                            | "group"
                            | "group_with"
                            | "group_budgeted"
                            | "group_with_budget"
                            | "group_on"
                            | "group_with_on"
                            | "group_budgeted_on"
                            | "group_with_budget_on"
                    )
                {
                    let is_group = matches!(
                        name.as_str(),
                        "group"
                            | "group_with"
                            | "group_budgeted"
                            | "group_with_budget"
                            | "group_on"
                            | "group_with_on"
                            | "group_budgeted_on"
                            | "group_with_budget_on"
                    );
                    let exec_idx = match name.as_str() {
                        "group_on" | "group_with_on" => Some(2usize),
                        "group_budgeted_on" | "group_with_budget_on" => Some(3usize),
                        _ => None,
                    };
                    let mut linear = if is_group { Lin::Group } else { Lin::None };
                    for (idx, a) in args.iter().enumerate() {
                        let take_arg = exec_idx != Some(idx);
                        let ak = self.expr(&a.expr, env, take_arg);
                        if !is_group {
                            linear = linear.merge(ak);
                        }
                    }
                    return linear;
                }
                let base = call_base;
                let n = match &base.kind {
                    ExprKind::Ident(n) => n.as_str(),
                    ExprKind::Path(p) => p.last_ident(),
                    _ => "",
                };
                if matches!(&base.kind,ExprKind::Path(p) if p.display_str().starts_with("core::fs_"))
                    && !self.io_library
                {
                    self.fail(e.span, "file handles must be accessed through std::fs");
                }
                if matches!(&base.kind,ExprKind::Path(p) if p.display_str().starts_with("core::net_"))
                    && !self.io_library
                {
                    self.fail(
                        e.span,
                        "socket handles must be accessed through std::net or std::tls",
                    );
                }
                if matches!(
                    &base.kind,
                    ExprKind::Path(p) if {
                        let name = p.display_str();
                        name.starts_with("core::sha256_")
                            || name.starts_with("core::sha384_")
                            || name.starts_with("core::sha512_")
                            || name.starts_with("core::ed25519_")
                            || name.starts_with("core::ecdsa_p256_")
                            || name.starts_with("core::ecdsa_p384_")
                            || name.starts_with("core::x25519_")
                            || name.starts_with("core::ml_dsa65_")
                            || name.starts_with("core::ml_dsa87_")
                            || name.starts_with("core::secret_")
                    }
                ) && !self.crypto_library
                {
                    self.fail(
                        e.span,
                        "cryptographic handles must be accessed through std::crypto",
                    );
                }
                self.process_primitive(base);
                // The function the shared resolver names (the method for `x.name(..)`).
                let sig = self.sigs.callee(base);
                let mut payload = Lin::None;
                let mut generic_linear_returned = false;
                let task_group_method = match &base.kind {
                    ExprKind::Field { name, .. }
                        if matches!(
                            name.as_str(),
                            "spawn_reserved" | "release_permit" | "try_spawn" | "spawn"
                        ) && sig.is_some_and(|s| s.name == *name) =>
                    {
                        Some(name.as_str())
                    }
                    _ => None,
                };
                let method_receiver_in_callee = matches!(&base.kind, ExprKind::Field { .. })
                    && sig
                        .is_some_and(|s| matches!(s.params.first(), Some(Param::Receiver { .. })));
                if let ExprKind::Field { target, name } = &base.kind {
                    let receiver_move = self.sigs.receiver_moves(name, args.len());
                    let r = self.expr(target, env, receiver_move);
                    if r == Lin::Handle
                        && let Some(s) = sig
                        && s.ret_type.as_ref().is_some_and(|rt| {
                            s.generics
                                .iter()
                                .any(|g| !g.is_effect && type_mentions_generic(rt, &g.name))
                        })
                    {
                        generic_linear_returned = true;
                    }
                }
                let param_offset = usize::from(method_receiver_in_callee);
                for (i, a) in args.iter().enumerate() {
                    let constructor = matches!(
                        n,
                        "Some"
                            | "Ok"
                            | "Err"
                            | "SpawnFull"
                            | "SpawnBudgetExceeded"
                            | "SpawnDrainRequired"
                            | "SpawnClosed"
                            | "SpawnFailed"
                            | "SpawnCancelled"
                    );
                    let param = sig.and_then(|s| s.params.get(i + param_offset));
                    let receiver_move = matches!(
                        param,
                        Some(Param::Receiver {
                            mode: ParamMode::Move,
                            ..
                        })
                    );
                    let task_input_consume = matches!(
                        (task_group_method, i),
                        (Some("spawn_reserved"), 1) | (Some("try_spawn" | "spawn"), 0)
                    );
                    let consuming = a.mode == ParamMode::Move
                        || constructor
                        || receiver_move
                        || task_input_consume;
                    let r = self.expr(&a.expr, env, consuming);
                    if r.is_linear() && !constructor {
                        let allowed_param = if task_input_consume {
                            if matches!(task_group_method, Some("try_spawn" | "spawn")) {
                                generic_linear_returned = true;
                            }
                            true
                        } else {
                            match (sig, param) {
                                (Some(_), Some(Param::Receiver { .. })) => true,
                                (
                                    Some(_),
                                    Some(Param::Named {
                                        ty: ParamType::Type(t),
                                        ..
                                    }),
                                ) if resource(t) => true,
                                (
                                    Some(s),
                                    Some(Param::Named {
                                        mode,
                                        ty: ParamType::Type(t),
                                        ..
                                    }),
                                ) => {
                                    let generic_param = s.generics.iter().find(|g| {
                                        !g.is_effect && type_mentions_generic(t, &g.name)
                                    });
                                    if let Some(g) = generic_param {
                                        let returns_generic = s
                                            .ret_type
                                            .as_ref()
                                            .is_some_and(|rt| type_mentions_generic(rt, &g.name));
                                        if *mode == ParamMode::Move {
                                            if returns_generic {
                                                generic_linear_returned = true;
                                                true
                                            } else {
                                                false
                                            }
                                        } else {
                                            true
                                        }
                                    } else {
                                        false
                                    }
                                }
                                _ => false,
                            }
                        };
                        if !allowed_param {
                            self.fail(
                                a.span,
                                &format!(
                                    "linear handle requires a declared resource parameter{}",
                                    named(&a.expr)
                                ),
                            );
                        }
                        if r == Lin::Handle
                            && let (Some(s), Some(Param::Receiver { .. })) = (sig, param)
                            && s.ret_type.as_ref().is_some_and(|rt| {
                                s.generics
                                    .iter()
                                    .any(|g| !g.is_effect && type_mentions_generic(rt, &g.name))
                            })
                        {
                            generic_linear_returned = true;
                        }
                    }
                    if constructor {
                        payload = payload.merge(r);
                    }
                }
                let ret_kind = sig
                    .and_then(|s| s.ret_type.as_ref())
                    .map(resource_kind)
                    .unwrap_or(Lin::None);
                let gen_kind = if generic_linear_returned {
                    Lin::Handle
                } else {
                    Lin::None
                };
                self.last_user = sig
                    .and_then(|s| s.ret_type.as_ref())
                    .is_some_and(type_is_user_linear);
                return payload.merge(gen_kind).merge(ret_kind);
            }
            ExprKind::Field { target, .. } => {
                if self.expr(target, env, false).is_linear()
                    && !self.io_library
                    && !self.compression_library
                    && !self.crypto_library
                    && !self.process_library
                    && !self.task_library
                    && !USER_LINEAR.with(|s| !s.borrow().is_empty())
                {
                    self.fail(
                        e.span,
                        &format!(
                            "resource representation is private to its standard module{}",
                            named(e)
                        ),
                    );
                }
            }
            ExprKind::StructLit { path, fields } => {
                let mut r = Lin::None;
                for f in fields {
                    r = r.merge(self.expr(&f.value, env, true));
                }
                if user_linear(path.last_ident()) {
                    self.last_user = true;
                    return Lin::Handle;
                }
                if linear_handle(path.last_ident()) {
                    let authorized = if path.last_ident() == "std__fs__Mmap" {
                        self.mapping_library
                    } else if path.last_ident().starts_with("std__compress__") {
                        self.compression_library
                    } else if path.last_ident().starts_with("std__crypto__") {
                        self.crypto_library
                    } else if path.last_ident().starts_with("std__process__") {
                        self.process_library
                    } else if path.last_ident().starts_with("std__task__") {
                        self.task_library
                    } else {
                        self.io_library
                    };
                    if !authorized {
                        self.fail(
                            e.span,
                            "linear handles must be opened through their standard module",
                        );
                    }
                    return if path.last_ident() == "std__task__TaskGroup" {
                        Lin::Group
                    } else {
                        Lin::Handle
                    };
                }
                if r.is_linear() {
                    self.fail(e.span, "handle ownership must remain explicit");
                }
            }
            ExprKind::Match { scrutinee, arms } => {
                let r = self.expr(scrutinee, env, true);
                let err_linear = is_err_linear_expr(scrutinee);
                let mut yes = Lin::None;
                let mut end = env.clone();
                for a in arms {
                    let mut arm = env.clone();
                    let arm_linear = if err_linear {
                        if matches!(&a.pattern, Pattern::Variant { path, .. } if path.last_ident() == "Err")
                        {
                            r
                        } else {
                            Lin::None
                        }
                    } else if !matches!(&a.pattern, Pattern::Variant { path, .. } if path.last_ident() == "Err")
                    {
                        r
                    } else {
                        Lin::None
                    };
                    bind(&a.pattern, arm_linear, &mut arm);
                    yes = yes.merge(self.expr(&a.body, &mut arm, take));
                    if !expr_diverges(&a.body) {
                        join(&mut end, &arm);
                    }
                }
                *env = end;
                return yes;
            }
            ExprKind::Block(b) => return self.block(b, env, take),
            ExprKind::Grouped(x) | ExprKind::Try(x) => return self.expr(x, env, take),
            ExprKind::Return(Some(x)) => {
                self.expr(x, env, true);
            }
            ExprKind::If {
                cond,
                then_branch,
                else_branch,
            } => {
                self.expr(cond, env, false);
                let mut a = env.clone();
                let yes = self.block(then_branch, &mut a, take);
                let mut b = env.clone();
                let no = else_branch
                    .as_ref()
                    .map(|x| self.expr(x, &mut b, take))
                    .unwrap_or(Lin::None);
                let then_div = block_diverges(then_branch);
                let else_div = else_branch.as_ref().is_some_and(|x| expr_diverges(x));
                match (then_div, else_div) {
                    (false, false) => {
                        *env = b;
                        join(env, &a);
                    }
                    (true, false) => *env = b,
                    (false, true) => *env = a,
                    (true, true) => {}
                }
                return yes.merge(no);
            }
            ExprKind::For { iter, body, .. }
            | ExprKind::While {
                cond: iter, body, ..
            } => {
                self.expr(iter, env, false);
                let before = env.clone();
                self.block(body, env, false);
                if *env != before {
                    let moved = changed(env, &before);
                    self.fail(
                        e.span,
                        &format!("a loop may move a handle more than once{moved}"),
                    );
                }
            }
            ExprKind::Tuple(es) | ExprKind::ArrayLit(es) => {
                for x in es {
                    if self.expr(x, env, true).is_linear() {
                        self.fail(
                            x.span,
                            &format!("handle ownership must remain explicit{}", named(x)),
                        );
                    }
                }
            }
            ExprKind::Await(x) => return self.expr(x, env, take),
            ExprKind::Unary { expr: x, .. } | ExprKind::Cast { expr: x, .. } | ExprKind::Old(x) => {
                if self.expr(x, env, false).is_linear() {
                    self.fail(
                        e.span,
                        &format!("linear handle used as a scalar{}", named(x)),
                    );
                }
            }
            ExprKind::Binary { lhs, rhs, .. } => {
                self.expr(lhs, env, false);
                self.expr(rhs, env, false);
            }
            ExprKind::Closure { body, .. } => {
                let mut closed = env.clone();
                self.expr(body, &mut closed, false);
                if closed != *env {
                    let moved = changed(&closed, env);
                    self.fail(
                        e.span,
                        &format!("callback cannot move a captured handle{moved}"),
                    );
                }
            }
            ExprKind::Bracket { target, items } => {
                self.expr(target, env, false);
                for i in items {
                    if let BracketItem::Expr(x) = i {
                        self.expr(x, env, false);
                    }
                }
            }
            _ => {}
        }
        Lin::None
    }
}

fn block_diverges(b: &Block) -> bool {
    b.stmts.iter().any(|s| match &s.kind {
        StmtKind::Expr(e) => expr_diverges(e),
        _ => false,
    }) || b.tail.as_ref().is_some_and(|e| expr_diverges(e))
}

fn expr_diverges(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Return(_) => true,
        ExprKind::Block(b) => block_diverges(b),
        ExprKind::Grouped(x) => expr_diverges(x),
        ExprKind::If {
            then_branch,
            else_branch: Some(else_e),
            ..
        } => block_diverges(then_branch) && expr_diverges(else_e),
        ExprKind::Match { arms, .. } => {
            !arms.is_empty() && arms.iter().all(|a| expr_diverges(&a.body))
        }
        _ => false,
    }
}

fn is_err_linear_expr(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Grouped(inner) | ExprKind::Await(inner) => is_err_linear_expr(inner),
        ExprKind::Call { callee, .. } => {
            let base = match &callee.kind {
                ExprKind::Bracket { target, .. } => target.as_ref(),
                _ => callee,
            };
            matches!(
                &base.kind,
                ExprKind::Field { name, .. } if matches!(name.as_str(), "try_spawn" | "spawn")
            )
        }
        _ => false,
    }
}
