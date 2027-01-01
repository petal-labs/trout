//! Rich LSP 3.17 intelligence features for `trout lsp`:
//! - Semantic tokens (`textDocument/semanticTokens/full`)
//! - Inlay hints (`textDocument/inlayHint`: inferred types, `@p` regions, `FutureFrame` sizes, proof badges)
//! - Find references (`textDocument/references`)
//! - Rename (`textDocument/prepareRename` + `textDocument/rename`)
//! - Quick-fix code actions (`textDocument/codeAction`: missing `! Effect`, `mut @stack`, formatting)
//! - Proof status query (`trout/proofStatus`) for editor gutter/inline decorations.

use crate::json_rpc::{json_bool, json_int, json_obj_get, json_str};
use crate::lsp::{
    IndexedSymbol, LspState, build_formatting_edits, fmt_type, make_location, span_to_lsp_range,
};
use crate::positions::{EditorMap, lsp_pos_to_offset};
use std::collections::{BTreeMap, BTreeSet};
use trout_check::CheckOptions;
use trout_core::JsonVal;
use trout_kernel::ProofStatus;
use trout_syntax::ast::*;
use trout_syntax::lexer::{Keyword, TokenKind, lex};
use trout_syntax::parser::is_primitive_type;
use trout_syntax::{Span, parse_source};
use trout_verify::{VerificationReport, verify_workspace};

pub const SEMANTIC_TOKEN_TYPES: &[&str] = &[
    "keyword",    // 0
    "type",       // 1
    "struct",     // 2
    "enum",       // 3
    "enumMember", // 4
    "interface",  // 5
    "function",   // 6
    "method",     // 7
    "parameter",  // 8
    "variable",   // 9
    "property",   // 10
    "number",     // 11
    "string",     // 12
    "comment",    // 13
    "operator",   // 14
    "decorator",  // 15
    "macro",      // 16 (verification/contract directives: req/ens/inv/dec/old/forall/exists/ghost)
    "namespace",  // 17
];

pub const SEMANTIC_TOKEN_MODIFIERS: &[&str] = &[
    "declaration",    // bit 0
    "definition",     // bit 1
    "readonly",       // bit 2
    "modification",   // bit 3
    "async",          // bit 4
    "defaultLibrary", // bit 5
];

const TT_KEYWORD: u32 = 0;
const TT_TYPE: u32 = 1;
const TT_STRUCT: u32 = 2;
const TT_ENUM: u32 = 3;
const TT_ENUM_MEMBER: u32 = 4;
const TT_INTERFACE: u32 = 5;
const TT_FUNCTION: u32 = 6;
const TT_METHOD: u32 = 7;
const TT_PARAMETER: u32 = 8;
const TT_VARIABLE: u32 = 9;
const TT_PROPERTY: u32 = 10;
const TT_NUMBER: u32 = 11;
const TT_STRING: u32 = 12;
const TT_COMMENT: u32 = 13;
const TT_OPERATOR: u32 = 14;
const TT_DECORATOR: u32 = 15;
const TT_MACRO: u32 = 16;

const MOD_DECLARATION: u32 = 1 << 0;
const MOD_READONLY: u32 = 1 << 2;
const MOD_MODIFICATION: u32 = 1 << 3;
const MOD_ASYNC: u32 = 1 << 4;
const MOD_DEFAULT_LIB: u32 = 1 << 5;

pub fn semantic_tokens_capability() -> JsonVal {
    let mut legend = BTreeMap::new();
    legend.insert(
        "tokenTypes".into(),
        JsonVal::Array(
            SEMANTIC_TOKEN_TYPES
                .iter()
                .map(|s| JsonVal::Str((*s).into()))
                .collect(),
        ),
    );
    legend.insert(
        "tokenModifiers".into(),
        JsonVal::Array(
            SEMANTIC_TOKEN_MODIFIERS
                .iter()
                .map(|s| JsonVal::Str((*s).into()))
                .collect(),
        ),
    );
    let mut provider = BTreeMap::new();
    provider.insert("legend".into(), JsonVal::Object(legend));
    provider.insert("full".into(), JsonVal::Bool(true));
    JsonVal::Object(provider)
}

#[derive(Default)]
struct SemanticContext {
    fn_names: BTreeSet<String>,
    async_fns: BTreeSet<String>,
    method_names: BTreeSet<String>,
    struct_names: BTreeSet<String>,
    enum_names: BTreeSet<String>,
    variant_names: BTreeSet<String>,
    spec_names: BTreeSet<String>,
    param_names: BTreeSet<String>,
    pool_names: BTreeSet<String>,
    type_params: BTreeSet<String>,
    field_names: BTreeSet<String>,
}

fn collect_semantic_context(ast: &SourceFile, symbols: &[IndexedSymbol]) -> SemanticContext {
    let mut ctx = SemanticContext::default();
    for s in symbols {
        match s.lsp_kind {
            12 => {
                ctx.fn_names.insert(s.name.clone());
                if s.effects.iter().any(|e| e == "Async") {
                    ctx.async_fns.insert(s.name.clone());
                }
            }
            6 => {
                ctx.method_names.insert(s.name.clone());
                if s.effects.iter().any(|e| e == "Async") {
                    ctx.async_fns.insert(s.name.clone());
                }
            }
            23 => {
                ctx.struct_names.insert(s.name.clone());
            }
            10 => {
                ctx.enum_names.insert(s.name.clone());
            }
            22 => {
                ctx.variant_names.insert(s.name.clone());
            }
            11 => {
                ctx.spec_names.insert(s.name.clone());
            }
            8 => {
                ctx.field_names.insert(s.name.clone());
            }
            _ => {}
        }
    }
    for v in ["Some", "None", "Ok", "Err", "PoolFull"] {
        ctx.variant_names.insert(v.to_string());
    }
    for item in &ast.items {
        match &item.kind {
            TopItemKind::Fn(d) | TopItemKind::GhostFn(d) => {
                collect_fn_sig_ctx(&d.sig, &mut ctx);
                collect_block_pools(&d.body, &mut ctx);
            }
            TopItemKind::Struct(st) => {
                ctx.struct_names.insert(st.name.clone());
                for g in &st.generics {
                    ctx.type_params.insert(g.name.clone());
                }
                for f in &st.fields {
                    ctx.field_names.insert(f.name.clone());
                }
            }
            TopItemKind::Enum(en) => {
                ctx.enum_names.insert(en.name.clone());
                for g in &en.generics {
                    ctx.type_params.insert(g.name.clone());
                }
                for v in &en.variants {
                    ctx.variant_names.insert(v.name.clone());
                }
            }
            TopItemKind::Spec(sp) => {
                ctx.spec_names.insert(sp.path.last_ident().to_string());
                for g in &sp.generics {
                    ctx.type_params.insert(g.name.clone());
                }
                for m in &sp.members {
                    match &m.kind {
                        SpecMemberKind::FnSig(sig) => collect_fn_sig_ctx(sig, &mut ctx),
                        SpecMemberKind::GhostFn(d) => collect_fn_sig_ctx(&d.sig, &mut ctx),
                        SpecMemberKind::Struct(st) => {
                            ctx.struct_names.insert(st.name.clone());
                        }
                        SpecMemberKind::Enum(en) => {
                            ctx.enum_names.insert(en.name.clone());
                        }
                        _ => {}
                    }
                }
            }
            TopItemKind::Impl(imp) => {
                for m in &imp.members {
                    if let ImplMemberKind::Fn(d) | ImplMemberKind::GhostFn(d) = &m.kind {
                        collect_fn_sig_ctx(&d.sig, &mut ctx);
                        collect_block_pools(&d.body, &mut ctx);
                    }
                }
            }
            TopItemKind::ExternBlock(eb) => {
                for sig in &eb.fns {
                    collect_fn_sig_ctx(sig, &mut ctx);
                }
            }
            _ => {}
        }
    }
    ctx
}

fn collect_fn_sig_ctx(sig: &FnSig, ctx: &mut SemanticContext) {
    ctx.fn_names.insert(sig.name.clone());
    if sig.effects.iter().any(|e| e.name == "Async") {
        ctx.async_fns.insert(sig.name.clone());
    }
    for g in &sig.generics {
        ctx.type_params.insert(g.name.clone());
    }
    for p in &sig.params {
        if let Param::Named { name, ty, .. } = p {
            ctx.param_names.insert(name.clone());
            if matches!(ty, ParamType::StackPool) {
                ctx.pool_names.insert(name.clone());
            }
        }
    }
}

fn collect_block_pools(blk: &Block, ctx: &mut SemanticContext) {
    for st in &blk.stmts {
        if let StmtKind::Pool { name, .. } = &st.kind {
            ctx.pool_names.insert(name.clone());
        }
    }
}

fn is_builtin_type(name: &str) -> bool {
    is_primitive_type(name)
        || matches!(
            name,
            "Slice"
                | "Str"
                | "Bytes"
                | "Option"
                | "Result"
                | "Box"
                | "StackPool"
                | "SlotPool"
                | "SlicePool"
                | "ArenaPool"
                | "SharedPool"
                | "TaskPool"
                | "PoolFull"
                | "DetachedHandle"
                | "DetachedSpan"
        )
}

fn is_known_effect(name: &str) -> bool {
    matches!(
        name,
        "Alloc"
            | "Mem"
            | "Async"
            | "Process"
            | "Net"
            | "FS"
            | "IO"
            | "Clock"
            | "Rand"
            | "Env"
            | "FFI"
    )
}

fn scan_comment_spans(src: &str) -> Vec<Span> {
    let mut out = Vec::new();
    let bytes = src.as_bytes();
    let mut i = 0;
    let mut in_str = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'"' || b == b'\n' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_str = true;
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            let start = i;
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            let end = if bytes[i - 1] == b'\r' { i - 1 } else { i };
            out.push(Span::new(start, end));
            continue;
        }
        i += 1;
    }
    out
}

pub fn build_semantic_tokens_full(state: &LspState, uri: &str) -> JsonVal {
    let Some(src) = state.raw_docs.get(uri) else {
        let mut o = BTreeMap::new();
        o.insert("data".into(), JsonVal::Array(vec![]));
        return JsonVal::Object(o);
    };
    let map = EditorMap::new(uri, src);
    let symbols = state.index_symbols();
    let ctx = parse_source(src)
        .map(|ast| collect_semantic_context(&ast, &symbols))
        .unwrap_or_default();

    // (line, col, utf16_len, token_type, token_modifiers)
    let mut raw: Vec<(usize, usize, usize, u32, u32)> = Vec::new();

    for cspan in scan_comment_spans(src) {
        if cspan.end > cspan.start {
            let lc = map.line_col(cspan.start);
            let len = src[cspan.start..cspan.end].encode_utf16().count();
            raw.push((
                lc.line.saturating_sub(1),
                lc.col.saturating_sub(1),
                len,
                TT_COMMENT,
                0,
            ));
        }
    }

    if let Ok(tokens) = lex(src) {
        for idx in 0..tokens.len() {
            let tok = &tokens[idx];
            if matches!(tok.kind, TokenKind::Eof) || tok.span.end <= tok.span.start {
                continue;
            }
            let prev = idx.checked_sub(1).map(|i| &tokens[i].kind);
            let next = tokens.get(idx + 1).map(|t| &t.kind);

            let classified: Option<(u32, u32)> = match &tok.kind {
                TokenKind::Kw(kw) => match kw {
                    Keyword::Req
                    | Keyword::Ens
                    | Keyword::Inv
                    | Keyword::Dec
                    | Keyword::Old
                    | Keyword::Forall
                    | Keyword::Exists
                    | Keyword::Ghost => Some((TT_MACRO, 0)),
                    Keyword::SelfKw => Some((TT_VARIABLE, MOD_READONLY)),
                    _ => Some((TT_KEYWORD, 0)),
                },
                TokenKind::IntLit(_) | TokenKind::FloatLit(_) => Some((TT_NUMBER, 0)),
                TokenKind::StringLit(_) => Some((TT_STRING, 0)),
                TokenKind::At => Some((TT_DECORATOR, 0)),
                TokenKind::Plus
                | TokenKind::Minus
                | TokenKind::Star
                | TokenKind::Slash
                | TokenKind::Percent
                | TokenKind::PlusWrap
                | TokenKind::MinusWrap
                | TokenKind::StarWrap
                | TokenKind::PlusSat
                | TokenKind::MinusSat
                | TokenKind::StarSat
                | TokenKind::PlusChk
                | TokenKind::MinusChk
                | TokenKind::StarChk
                | TokenKind::Eq
                | TokenKind::PlusEq
                | TokenKind::MinusEq
                | TokenKind::StarEq
                | TokenKind::SlashEq
                | TokenKind::EqEq
                | TokenKind::BangEq
                | TokenKind::Lt
                | TokenKind::Le
                | TokenKind::Gt
                | TokenKind::Ge
                | TokenKind::AndAnd
                | TokenKind::OrOr
                | TokenKind::Bang
                | TokenKind::Question
                | TokenKind::Arrow
                | TokenKind::FatArrow
                | TokenKind::DotDot
                | TokenKind::Shl
                | TokenKind::Shr => Some((TT_OPERATOR, 0)),
                TokenKind::Ident(name) => {
                    let mut mods = 0u32;
                    let is_decl = matches!(
                        prev,
                        Some(
                            TokenKind::Kw(Keyword::Fn)
                                | TokenKind::Kw(Keyword::Struct)
                                | TokenKind::Kw(Keyword::Enum)
                                | TokenKind::Kw(Keyword::Spec)
                                | TokenKind::Kw(Keyword::Type)
                                | TokenKind::Kw(Keyword::Const)
                                | TokenKind::Kw(Keyword::Pool)
                        )
                    );
                    if is_decl {
                        mods |= MOD_DECLARATION;
                    }
                    let tt = if matches!(prev, Some(TokenKind::At)) {
                        if name == "stack" {
                            mods |= MOD_DEFAULT_LIB;
                        }
                        TT_DECORATOR
                    } else if matches!(prev, Some(TokenKind::Bang))
                        || is_known_effect(name)
                        || is_builtin_type(name)
                    {
                        mods |= MOD_DEFAULT_LIB;
                        TT_TYPE
                    } else if matches!(prev, Some(TokenKind::Kw(Keyword::Fn))) {
                        if ctx.async_fns.contains(name) {
                            mods |= MOD_ASYNC;
                        }
                        TT_FUNCTION
                    } else if ctx.struct_names.contains(name) {
                        TT_STRUCT
                    } else if ctx.enum_names.contains(name) {
                        TT_ENUM
                    } else if ctx.spec_names.contains(name) {
                        TT_INTERFACE
                    } else if ctx.variant_names.contains(name) {
                        TT_ENUM_MEMBER
                    } else if ctx.type_params.contains(name) {
                        TT_TYPE
                    } else if matches!(prev, Some(TokenKind::Dot)) {
                        if matches!(next, Some(TokenKind::LParen | TokenKind::LBracket))
                            || ctx.method_names.contains(name)
                        {
                            if ctx.async_fns.contains(name) {
                                mods |= MOD_ASYNC;
                            }
                            TT_METHOD
                        } else {
                            TT_PROPERTY
                        }
                    } else if matches!(next, Some(TokenKind::LParen)) || ctx.fn_names.contains(name)
                    {
                        if ctx.async_fns.contains(name) {
                            mods |= MOD_ASYNC;
                        }
                        TT_FUNCTION
                    } else if ctx.pool_names.contains(name) {
                        mods |= MOD_MODIFICATION;
                        TT_PARAMETER
                    } else if ctx.param_names.contains(name) {
                        TT_PARAMETER
                    } else if ctx.field_names.contains(name)
                        && matches!(next, Some(TokenKind::Colon))
                    {
                        TT_PROPERTY
                    } else if name.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
                        TT_TYPE
                    } else {
                        TT_VARIABLE
                    };
                    Some((tt, mods))
                }
                _ => None,
            };

            if let Some((tt, mods)) = classified {
                let start_lc = map.line_col(tok.span.start);
                let end_lc = map.line_col(tok.span.end);
                if start_lc.line == end_lc.line {
                    let slice = &src[tok.span.start..tok.span.end];
                    let len = slice.encode_utf16().count();
                    if len > 0 {
                        raw.push((
                            start_lc.line.saturating_sub(1),
                            start_lc.col.saturating_sub(1),
                            len,
                            tt,
                            mods,
                        ));
                    }
                }
            }
        }
    }

    raw.sort_by_key(|t| (t.0, t.1));

    let mut data = Vec::with_capacity(raw.len() * 5);
    let mut prev_line = 0usize;
    let mut prev_col = 0usize;
    let mut has_prev = false;
    for (line, col, len, tt, mods) in raw {
        if has_prev && line == prev_line && col < prev_col {
            continue;
        }
        let delta_line = line - prev_line;
        let delta_start = if delta_line == 0 { col - prev_col } else { col };
        data.push(JsonVal::Int(delta_line as i128));
        data.push(JsonVal::Int(delta_start as i128));
        data.push(JsonVal::Int(len as i128));
        data.push(JsonVal::Int(tt as i128));
        data.push(JsonVal::Int(mods as i128));
        prev_line = line;
        prev_col = col;
        has_prev = true;
    }

    let mut out = BTreeMap::new();
    out.insert("data".into(), JsonVal::Array(data));
    JsonVal::Object(out)
}

// -----------------------------------------------------------------------------
// Inlay Hints (`textDocument/inlayHint`) & Proof Status (`trout/proofStatus`)
// -----------------------------------------------------------------------------

fn parse_lsp_range(params: Option<&JsonVal>) -> Option<((usize, usize), (usize, usize))> {
    let range = params.and_then(|p| json_obj_get(p, "range"))?;
    let s = json_obj_get(range, "start")?;
    let e = json_obj_get(range, "end")?;
    let sl = json_obj_get(s, "line").and_then(json_int)?.max(0) as usize;
    let sc = json_obj_get(s, "character").and_then(json_int)?.max(0) as usize;
    let el = json_obj_get(e, "line").and_then(json_int)?.max(0) as usize;
    let ec = json_obj_get(e, "character").and_then(json_int)?.max(0) as usize;
    Some(((sl, sc), (el, ec)))
}

fn pos_in_range(line: usize, col: usize, range: Option<((usize, usize), (usize, usize))>) -> bool {
    let Some(((sl, sc), (el, ec))) = range else {
        return true;
    };
    (line, col) >= (sl, sc) && (line, col) <= (el, ec)
}

fn make_inlay_hint(
    line: usize,
    col: usize,
    label: String,
    kind: Option<i128>,
    padding_left: bool,
    tooltip: Option<String>,
) -> JsonVal {
    let mut pos = BTreeMap::new();
    pos.insert("line".into(), JsonVal::Int(line as i128));
    pos.insert("character".into(), JsonVal::Int(col as i128));

    let mut hint = BTreeMap::new();
    hint.insert("position".into(), JsonVal::Object(pos));
    hint.insert("label".into(), JsonVal::Str(label));
    if let Some(k) = kind {
        hint.insert("kind".into(), JsonVal::Int(k));
    }
    if padding_left {
        hint.insert("paddingLeft".into(), JsonVal::Bool(true));
    }
    if let Some(tt) = tooltip {
        hint.insert("tooltip".into(), JsonVal::Str(tt));
    }
    JsonVal::Object(hint)
}

fn pattern_span(pat: &Pattern) -> Span {
    match pat {
        Pattern::Ident(_, sp)
        | Pattern::MutIdent(_, sp)
        | Pattern::Wildcard(sp)
        | Pattern::IntLit(_, sp)
        | Pattern::BoolLit(_, sp)
        | Pattern::Tuple(_, sp)
        | Pattern::Variant { span: sp, .. } => *sp,
    }
}

fn collect_workspace_fn_sigs(state: &LspState) -> BTreeMap<String, FnSig> {
    let mut sigs = BTreeMap::new();
    for (_, _, ast) in state.db.parsed_entries() {
        for item in &ast.items {
            match &item.kind {
                TopItemKind::Fn(d) | TopItemKind::GhostFn(d) => {
                    sigs.insert(d.sig.name.clone(), d.sig.clone());
                }
                TopItemKind::Spec(sp) => {
                    let prefix = sp.path.display_str();
                    for m in &sp.members {
                        if let SpecMemberKind::FnSig(sig) = &m.kind {
                            sigs.insert(sig.name.clone(), sig.clone());
                            sigs.insert(format!("{prefix}::{}", sig.name), sig.clone());
                        }
                    }
                }
                TopItemKind::Impl(imp) => {
                    let prefix = imp.path.display_str();
                    for m in &imp.members {
                        if let ImplMemberKind::Fn(d) = &m.kind {
                            sigs.entry(d.sig.name.clone())
                                .or_insert_with(|| d.sig.clone());
                            sigs.insert(format!("{prefix}::{}", d.sig.name), d.sig.clone());
                        }
                    }
                }
                TopItemKind::ExternBlock(eb) => {
                    for sig in &eb.fns {
                        sigs.insert(sig.name.clone(), sig.clone());
                    }
                }
                _ => {}
            }
        }
    }
    sigs
}

fn unwrap_result_ok_type(ty: &str) -> Option<String> {
    let inner = ty.strip_prefix("Result[")?;
    let mut depth = 0usize;
    let mut split_idx = None;
    for (i, ch) in inner.char_indices() {
        match ch {
            '[' | '(' => depth += 1,
            ']' => {
                if depth == 0 {
                    break;
                }
                depth -= 1;
            }
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                split_idx = Some(i);
                break;
            }
            _ => {}
        }
    }
    let ok_ty = inner[..split_idx?].trim();
    // Propagate trailing `@region` outside `Result[T, E] @p` onto `T`
    let after_bracket = inner
        .rfind(']')
        .map(|i| inner[i + 1..].trim())
        .unwrap_or("");
    if !after_bracket.is_empty() && !ok_ty.contains('@') {
        Some(format!("{ok_ty} {after_bracket}"))
    } else {
        Some(ok_ty.to_string())
    }
}

fn infer_expr_type(
    expr: &Expr,
    env: &BTreeMap<String, String>,
    fn_sigs: &BTreeMap<String, FnSig>,
) -> Option<String> {
    match &expr.kind {
        ExprKind::IntLit(_) => Some("i64".into()),
        ExprKind::FloatLit(_) => Some("f64".into()),
        ExprKind::StringLit(_) => Some("Str".into()),
        ExprKind::BoolLit(_) => Some("bool".into()),
        ExprKind::Ident(n) => env.get(n).cloned(),
        ExprKind::Grouped(inner) => infer_expr_type(inner, env, fn_sigs),
        ExprKind::Cast { ty, .. } => Some(fmt_type(ty)),
        ExprKind::StructLit { path, .. } => Some(path.display_str()),
        ExprKind::Try(inner) => {
            let t = infer_expr_type(inner, env, fn_sigs)?;
            unwrap_result_ok_type(&t).or(Some(t))
        }
        ExprKind::Await(inner) => infer_expr_type(inner, env, fn_sigs),
        ExprKind::Field { target, name } => {
            if name == "len" {
                Some("usize".into())
            } else {
                let _ = target;
                None
            }
        }
        ExprKind::Unary { op, expr: inner } => match op {
            UnaryOp::Not => Some("bool".into()),
            UnaryOp::Neg | UnaryOp::BitNot => infer_expr_type(inner, env, fn_sigs),
        },
        ExprKind::Binary { op, lhs, .. } => match op {
            BinOp::Eq
            | BinOp::Ne
            | BinOp::Lt
            | BinOp::Le
            | BinOp::Gt
            | BinOp::Ge
            | BinOp::And
            | BinOp::Or => Some("bool".into()),
            BinOp::Range => None,
            _ => infer_expr_type(lhs, env, fn_sigs),
        },
        ExprKind::If {
            then_branch,
            else_branch,
            ..
        } => then_branch
            .tail
            .as_deref()
            .and_then(|e| infer_expr_type(e, env, fn_sigs))
            .or_else(|| {
                else_branch
                    .as_deref()
                    .and_then(|e| infer_expr_type(e, env, fn_sigs))
            }),
        ExprKind::Match { arms, .. } => {
            for arm in arms {
                if let Some(t) = infer_expr_type(&arm.body, env, fn_sigs) {
                    return Some(t);
                }
            }
            None
        }
        ExprKind::Call { callee, args } => {
            let (base_callee, type_args) = match &callee.kind {
                ExprKind::Bracket { target, items } => {
                    let tas: Vec<String> = items
                        .iter()
                        .filter_map(|it| match it {
                            BracketItem::Type(t) => Some(fmt_type(t)),
                            BracketItem::Expr(e) => match &e.kind {
                                ExprKind::Ident(n) => Some(n.clone()),
                                _ => None,
                            },
                            BracketItem::Effect(_) => None,
                        })
                        .collect();
                    (target.as_ref(), tas)
                }
                _ => (callee.as_ref(), Vec::new()),
            };

            // Pool & stdlib built-in methods with explicit `@p` region propagation
            if let ExprKind::Field { target, name } = &base_callee.kind {
                let recv_name = match &target.kind {
                    ExprKind::Ident(r) => Some(r.as_str()),
                    _ => None,
                };
                match name.as_str() {
                    "alloc_slice" => {
                        let elem = type_args.first().cloned().unwrap_or_else(|| "i64".into());
                        let reg = recv_name.map(|r| format!(" @{r}")).unwrap_or_default();
                        return Some(format!("Slice[{elem}]{reg}"));
                    }
                    "try_alloc_slice" => {
                        let elem = type_args.first().cloned().unwrap_or_else(|| "i64".into());
                        let reg = recv_name.map(|r| format!(" @{r}")).unwrap_or_default();
                        return Some(format!("Result[Slice[{elem}]{reg}, PoolFull]"));
                    }
                    "alloc_box" => {
                        let elem = type_args.first().cloned().unwrap_or_else(|| "T".into());
                        let reg = recv_name.map(|r| format!(" @{r}")).unwrap_or_default();
                        return Some(format!("Box[{elem}]{reg}"));
                    }
                    "try_alloc_box" => {
                        let elem = type_args.first().cloned().unwrap_or_else(|| "T".into());
                        let reg = recv_name.map(|r| format!(" @{r}")).unwrap_or_default();
                        return Some(format!("Result[Box[{elem}]{reg}, PoolFull]"));
                    }
                    "remaining" | "len" | "mark" => return Some("usize".into()),
                    "freeze" => return infer_expr_type(target, env, fn_sigs),
                    "try_split" => {
                        let reg = recv_name.map(|r| format!(" @{r}")).unwrap_or_default();
                        return Some(format!("Result[(@stack{reg}, @stack{reg}), PoolFull]"));
                    }
                    _ => {}
                }
            }

            let callee_name = match &base_callee.kind {
                ExprKind::Ident(n) => Some(n.clone()),
                ExprKind::Path(p) => Some(p.display_str()),
                ExprKind::Field { name, .. } => Some(name.clone()),
                _ => None,
            }?;

            match callee_name.as_str() {
                "fmt::concat" | "fmt::concat_u64" => {
                    let pool_arg = args.first().and_then(|a| match &a.expr.kind {
                        ExprKind::Ident(p) => Some(p.as_str()),
                        _ => None,
                    });
                    let reg = pool_arg.map(|r| format!(" @{r}")).unwrap_or_default();
                    return Some(format!("Result[Str{reg}, PoolFull]"));
                }
                "Bytes::try_alloc" => {
                    let pool_arg = args.first().and_then(|a| match &a.expr.kind {
                        ExprKind::Ident(p) => Some(p.as_str()),
                        _ => None,
                    });
                    let reg = pool_arg.map(|r| format!(" @{r}")).unwrap_or_default();
                    return Some(format!("Result[Bytes{reg}, PoolFull]"));
                }
                "ArenaPool::fixed" | "ArenaPool::try_reserve" => return Some("ArenaPool".into()),
                "SlicePool::fixed" | "SlicePool::try_reserve" => return Some("SlicePool".into()),
                "SlotPool::fixed" | "SlotPool::try_reserve" => return Some("SlotPool".into()),
                "layout_of" => return Some("usize".into()),
                _ => {}
            }

            if let Some(sig) = fn_sigs.get(&callee_name)
                && let Some(ret) = &sig.ret_type
            {
                let mut ret_str = fmt_type(ret);
                // Substitute callee pool param name `@p` with caller argument pool name `@my_pool`
                for (param, arg) in sig.params.iter().zip(args.iter()) {
                    if let Param::Named {
                        name: pname,
                        ty: ParamType::StackPool,
                        ..
                    } = param
                        && let ExprKind::Ident(actual_pool) = &arg.expr.kind
                    {
                        ret_str = ret_str.replace(&format!("@{pname}"), &format!("@{actual_pool}"));
                    }
                }
                // Substitute generic type parameter when explicit type args were supplied
                for (gp, ta) in sig.generics.iter().filter(|g| !g.is_effect).zip(&type_args) {
                    if ret_str == gp.name {
                        ret_str = ta.clone();
                    }
                }
                return Some(ret_str);
            }
            None
        }
        _ => None,
    }
}

fn collect_block_inlay_hints(
    blk: &Block,
    env: &mut BTreeMap<String, String>,
    fn_sigs: &BTreeMap<String, FnSig>,
    map: &EditorMap,
    range: Option<((usize, usize), (usize, usize))>,
    hints: &mut Vec<JsonVal>,
) {
    for st in &blk.stmts {
        match &st.kind {
            StmtKind::Pool { name, value } => {
                env.insert(name.clone(), "@stack".into());
                // Find the identifier span right after `pool `
                let name_end = st.span.start + "pool ".len() + name.len();
                let lc = map.line_col(name_end);
                let (line, col) = (lc.line.saturating_sub(1), lc.col.saturating_sub(1));
                if pos_in_range(line, col, range) {
                    hints.push(make_inlay_hint(
                        line,
                        col,
                        ": @stack".into(),
                        Some(1),
                        false,
                        Some("Stack-allocated deterministic memory pool".into()),
                    ));
                }
                let _ = value;
            }
            StmtKind::Let {
                pattern, ty, value, ..
            } => {
                let inferred = ty
                    .as_ref()
                    .map(fmt_type)
                    .or_else(|| infer_expr_type(value, env, fn_sigs));
                if let Some(ref inf) = inferred {
                    match pattern {
                        Pattern::Ident(n, _) | Pattern::MutIdent(n, _) => {
                            env.insert(n.clone(), inf.clone());
                        }
                        Pattern::Tuple(pats, _) => {
                            // Handle `let (mut p1, mut p2) = p.try_split(...)`
                            if inf.contains("@stack") {
                                for p in pats {
                                    if let Pattern::Ident(n, _) | Pattern::MutIdent(n, _) = p {
                                        env.insert(n.clone(), "@stack".into());
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
                if ty.is_none()
                    && let Some(inf) = inferred
                    && !matches!(pattern, Pattern::Wildcard(_))
                {
                    let sp = pattern_span(pattern);
                    let lc = map.line_col(sp.end);
                    let (line, col) = (lc.line.saturating_sub(1), lc.col.saturating_sub(1));
                    if pos_in_range(line, col, range) {
                        hints.push(make_inlay_hint(
                            line,
                            col,
                            format!(": {inf}"),
                            Some(1),
                            false,
                            None,
                        ));
                    }
                }
                collect_expr_nested_blocks(value, env, fn_sigs, map, range, hints);
            }
            StmtKind::Assign { value, .. } | StmtKind::Expr(value) => {
                collect_expr_nested_blocks(value, env, fn_sigs, map, range, hints);
            }
        }
    }
    if let Some(tail) = &blk.tail {
        collect_expr_nested_blocks(tail, env, fn_sigs, map, range, hints);
    }
}

fn collect_expr_nested_blocks(
    expr: &Expr,
    env: &mut BTreeMap<String, String>,
    fn_sigs: &BTreeMap<String, FnSig>,
    map: &EditorMap,
    range: Option<((usize, usize), (usize, usize))>,
    hints: &mut Vec<JsonVal>,
) {
    match &expr.kind {
        ExprKind::Block(b) | ExprKind::For { body: b, .. } | ExprKind::While { body: b, .. } => {
            let mut inner = env.clone();
            collect_block_inlay_hints(b, &mut inner, fn_sigs, map, range, hints);
        }
        ExprKind::AsyncScope { body, .. } => {
            let mut inner = env.clone();
            collect_block_inlay_hints(body, &mut inner, fn_sigs, map, range, hints);
        }
        ExprKind::If {
            then_branch,
            else_branch,
            ..
        } => {
            let mut inner = env.clone();
            collect_block_inlay_hints(then_branch, &mut inner, fn_sigs, map, range, hints);
            if let Some(el) = else_branch {
                collect_expr_nested_blocks(el, env, fn_sigs, map, range, hints);
            }
        }
        ExprKind::Match { arms, .. } => {
            for arm in arms {
                collect_expr_nested_blocks(&arm.body, env, fn_sigs, map, range, hints);
            }
        }
        ExprKind::Try(inner) | ExprKind::Await(inner) | ExprKind::Grouped(inner) => {
            collect_expr_nested_blocks(inner, env, fn_sigs, map, range, hints);
        }
        _ => {}
    }
}

fn seed_fn_env(sig: &FnSig) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for p in &sig.params {
        if let Param::Named { name, ty, .. } = p {
            let t = match ty {
                ParamType::StackPool => "@stack".into(),
                ParamType::Type(t) => fmt_type(t),
            };
            env.insert(name.clone(), t);
        }
    }
    env
}

fn proof_badge_for_report(rep: &VerificationReport) -> (String, String) {
    let n = rep.total_obligations();
    match &rep.overall {
        ProofStatus::Proven { .. } if !rep.has_obligations() => (
            "○ no obligations".into(),
            format!("Checked (0 obligations, closure {})", rep.spec_closure_hash),
        ),
        ProofStatus::Proven { cert } => {
            let noun = if n == 1 { "obligation" } else { "obligations" };
            let how = match cert {
                Some(c) => format!("{}, cert {}, ", c.tier.as_str(), c.hash),
                None => "no certificate was produced, ".to_string(),
            };
            let rc = match rep.runtime_checked_obligations() {
                0 => String::new(),
                k => format!(", {k} runtime-checked"),
            };
            (
                format!("✓ proven ({n}{rc})"),
                format!(
                    "Verified {n} {noun}{rc} ({how}closure {})",
                    rep.spec_closure_hash
                ),
            )
        }
        ProofStatus::Refuted { .. } => {
            let msg = rep
                .obligations
                .iter()
                .find(|o| !o.status.is_proven())
                .map(|o| format!("[{}] {}", o.code, o.message))
                .unwrap_or_else(|| "Contract refuted by verifier".into());
            ("✗ refuted".into(), msg)
        }
        ProofStatus::Unknown { reason, detail } => (
            "? unknown".into(),
            format!("{}: {}", reason.as_str(), detail),
        ),
    }
}

pub fn build_inlay_hints(state: &LspState, uri: &str, params: Option<&JsonVal>) -> JsonVal {
    let Some(src) = state.raw_docs.get(uri) else {
        return JsonVal::Array(vec![]);
    };
    let Ok(ast) = parse_source(src) else {
        return JsonVal::Array(vec![]);
    };
    let map = EditorMap::new(uri, src);
    let range = parse_lsp_range(params);
    let checked = state.db.check(CheckOptions {
        strict_verify: false,
    });
    let files = state.db.files();
    let reports = verify_workspace(&files, &state.db.trust_modules, &state.db.policy);
    let fn_sigs = collect_workspace_fn_sigs(state);

    let mut hints = Vec::new();

    let mut emit_fn_hints = |qname: &str, decl: &FnDecl, attrs: &[Attr]| {
        let is_unverified = attrs
            .iter()
            .any(|a| a.name == "unverified" || a.name == "test" || a.name == "sim_test");
        let sig_end = map.line_col(decl.sig.span.end);
        let (line, col) = (
            sig_end.line.saturating_sub(1),
            sig_end.col.saturating_sub(1),
        );

        // 1. FutureFrame size hint for `! Async` functions
        if let Some(frame) = checked
            .async_frames
            .get(qname)
            .or_else(|| checked.async_frames.get(&decl.sig.name))
            && pos_in_range(line, col, range)
        {
            let locals_desc = if frame.captured_locals.is_empty() {
                "no captured locals across await".to_string()
            } else {
                let parts: Vec<String> = frame
                    .captured_locals
                    .iter()
                    .map(|(k, sz)| format!("{k}: {sz}B"))
                    .collect();
                format!("captured across await: {}", parts.join(", "))
            };
            hints.push(make_inlay_hint(
                line,
                col,
                format!(
                    "[FutureFrame: {}B, align {}]",
                    frame.total_size, frame.align
                ),
                None,
                true,
                Some(locals_desc),
            ));
        }

        // 2. Inline proof badge (`✓ proven (N)` / `○ no obligations` / `✗ refuted` / `? unknown`)
        if !is_unverified
            && let Some(rep) = reports
                .iter()
                .find(|r| r.symbol == qname || r.symbol == decl.sig.name)
            && pos_in_range(line, col, range)
        {
            let (badge, tooltip) = proof_badge_for_report(rep);
            hints.push(make_inlay_hint(
                line,
                col,
                format!("[{badge}]"),
                None,
                true,
                Some(tooltip),
            ));
        }

        // 3. Local `let` inferred types & `@p` regions
        let mut env = seed_fn_env(&decl.sig);
        collect_block_inlay_hints(&decl.body, &mut env, &fn_sigs, &map, range, &mut hints);
    };

    for item in &ast.items {
        match &item.kind {
            TopItemKind::Fn(decl) => emit_fn_hints(&decl.sig.name, decl, &item.attrs),
            TopItemKind::Impl(imp) => {
                for m in &imp.members {
                    if let ImplMemberKind::Fn(decl) = &m.kind {
                        let qname = trout_check::callable_keys::member_symbol(imp, &decl.sig.name);
                        let mut combined_attrs = item.attrs.clone();
                        combined_attrs.extend(m.attrs.clone());
                        emit_fn_hints(&qname, decl, &combined_attrs);
                    }
                }
            }
            _ => {}
        }
    }

    JsonVal::Array(hints)
}

/// Custom LSP request `trout/proofStatus` returning structured proof badges for VS Code decorations.
pub fn build_proof_status(state: &LspState, uri: &str) -> JsonVal {
    let mut entries = Vec::new();
    if let Some(src) = state.raw_docs.get(uri)
        && let Ok(ast) = parse_source(src)
    {
        let map = EditorMap::new(uri, src);
        let files = state.db.files();
        let reports = verify_workspace(&files, &state.db.trust_modules, &state.db.policy);

        let mut push_fn = |qname: &str, sig: &FnSig, attrs: &[Attr]| {
            if attrs
                .iter()
                .any(|a| a.name == "unverified" || a.name == "test" || a.name == "sim_test")
            {
                return;
            }
            if let Some(rep) = reports
                .iter()
                .find(|r| r.symbol == qname || r.symbol == sig.name)
            {
                let start = map.line_col(sig.span.start);
                let end = map.line_col(sig.span.end);
                let (badge, detail) = proof_badge_for_report(rep);
                let mut o = BTreeMap::new();
                o.insert("symbol".into(), JsonVal::Str(qname.to_string()));
                o.insert("status".into(), JsonVal::Str(rep.overall.tag().into()));
                o.insert("badge".into(), JsonVal::Str(badge));
                o.insert(
                    "obligationCount".into(),
                    JsonVal::Int(rep.total_obligations() as i128),
                );
                o.insert(
                    "hasObligations".into(),
                    JsonVal::Bool(rep.has_obligations()),
                );
                o.insert(
                    "line".into(),
                    JsonVal::Int(start.line.saturating_sub(1) as i128),
                );
                o.insert(
                    "character".into(),
                    JsonVal::Int(start.col.saturating_sub(1) as i128),
                );
                o.insert(
                    "endLine".into(),
                    JsonVal::Int(end.line.saturating_sub(1) as i128),
                );
                o.insert(
                    "endCharacter".into(),
                    JsonVal::Int(end.col.saturating_sub(1) as i128),
                );
                o.insert("detail".into(), JsonVal::Str(detail));
                insert_cert_fields(&mut o, &rep.overall);
                entries.push(JsonVal::Object(o));
            }
        };

        for item in &ast.items {
            match &item.kind {
                TopItemKind::Fn(decl) => push_fn(&decl.sig.name, &decl.sig, &item.attrs),
                TopItemKind::Impl(imp) => {
                    for m in &imp.members {
                        if let ImplMemberKind::Fn(decl) = &m.kind {
                            let qname =
                                trout_check::callable_keys::member_symbol(imp, &decl.sig.name);
                            let mut combined = item.attrs.clone();
                            combined.extend(m.attrs.clone());
                            push_fn(&qname, &decl.sig, &combined);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let mut out = BTreeMap::new();
    out.insert("uri".into(), JsonVal::Str(uri.into()));
    out.insert("entries".into(), JsonVal::Array(entries));
    JsonVal::Object(out)
}

// -----------------------------------------------------------------------------
// Find References & Rename (`textDocument/references`, `prepareRename`, `rename`)
// -----------------------------------------------------------------------------

fn ident_token_at(src: &str, line: usize, character: usize) -> Option<(String, Span)> {
    let offset = lsp_pos_to_offset(src, line, character);
    let tokens = lex(src).ok()?;
    for tok in &tokens {
        if let TokenKind::Ident(name) = &tok.kind
            && offset >= tok.span.start
            && offset <= tok.span.end
        {
            return Some((name.clone(), tok.span));
        }
    }
    None
}

fn enclosing_fn_span(src: &str, offset: usize) -> Option<Span> {
    let ast = parse_source(src).ok()?;
    for item in &ast.items {
        match &item.kind {
            TopItemKind::Fn(d) | TopItemKind::GhostFn(d) => {
                let sp = d.sig.span.merge(d.body.span);
                if offset >= sp.start && offset <= sp.end {
                    return Some(sp);
                }
            }
            TopItemKind::Impl(imp) => {
                for m in &imp.members {
                    if let ImplMemberKind::Fn(d) | ImplMemberKind::GhostFn(d) = &m.kind {
                        let sp = d.sig.span.merge(d.body.span);
                        if offset >= sp.start && offset <= sp.end {
                            return Some(sp);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn collect_identifier_occurrences(
    state: &LspState,
    uri: &str,
    name: &str,
    cursor_span: Span,
) -> Vec<(String, Span)> {
    // A linked name can differ from its source spelling. Collect declaration and use
    // tokens from the same binding so a sibling with the same leaf is never renamed.
    let resolutions = state.db.resolutions();
    let source_path = |uri: &str| {
        trout_check::paths::path_from_uri(uri).unwrap_or_else(|| std::path::PathBuf::from(uri))
    };
    let mut bound = BTreeMap::new();
    let mut definitions = BTreeMap::new();
    for (doc_uri, src) in &state.raw_docs {
        let path = source_path(doc_uri);
        for (span, reference) in resolutions.references(&path) {
            let decl = &reference.declaration;
            if decl.name != name || reference.remaining_segments != 0 {
                continue;
            }
            // The binder spans the whole path. Select only its final source token.
            if let Some(start) = span.end.checked_sub(name.len())
                && start >= span.start
                && src.get(start..span.end) == Some(name)
                && (start == span.start
                    || src[..start].trim_end().ends_with("::")
                    || src[..start].trim_end().ends_with('.'))
            {
                bound.insert((doc_uri.clone(), start, span.end), decl);
            }
            definitions.insert((&decl.file, decl.span.start), decl);
        }
        if let Some(imports) = resolutions.imports().get(&path) {
            for binding in imports.values().flatten() {
                let Some(decl) = binding.declaration.as_ref().filter(|d| d.name == name) else {
                    continue;
                };
                definitions.insert((&decl.file, decl.span.start), decl);
                let span = binding.use_span;
                if let Some(fragment) = src.get(span.start..span.end)
                    && let Ok(tokens) = lex(fragment)
                    && let Some(token) = tokens
                        .into_iter()
                        .take_while(|t| !matches!(t.kind, TokenKind::Kw(Keyword::As)))
                        .filter(|t| matches!(&t.kind, TokenKind::Ident(n) if n == name))
                        .last()
                {
                    bound.insert(
                        (
                            doc_uri.clone(),
                            span.start + token.span.start,
                            span.start + token.span.end,
                        ),
                        decl,
                    );
                }
            }
        }
    }
    for decl in definitions.into_values() {
        let dest = if decl.file.is_absolute() {
            trout_check::paths::file_uri(&decl.file)
        } else {
            decl.file.display().to_string()
        };
        if let Some(fragment) = state
            .raw_docs
            .get(&dest)
            .and_then(|s| s.get(decl.span.start..decl.span.end))
            && let Ok(tokens) = lex(fragment)
            && let Some(token) = tokens
                .into_iter()
                .find(|t| matches!(&t.kind, TokenKind::Ident(n) if n == name))
        {
            bound.insert(
                (
                    dest,
                    decl.span.start + token.span.start,
                    decl.span.start + token.span.end,
                ),
                decl,
            );
        }
    }
    if let Some(&target) = bound.get(&(uri.to_owned(), cursor_span.start, cursor_span.end)) {
        return bound
            .iter()
            .filter(|(_, decl)| std::sync::Arc::ptr_eq(decl, target))
            .map(|((uri, start, end), _)| (uri.clone(), Span::new(*start, *end)))
            .collect();
    }
    let symbols = state.index_symbols();
    let is_workspace_symbol = symbols
        .iter()
        .any(|s| s.name == name || s.qualified_name == name);

    let mut hits = Vec::new();
    if !is_workspace_symbol {
        // Local variable/parameter: restrict to enclosing function in `uri` when possible
        if let Some(src) = state.raw_docs.get(uri) {
            let scope = enclosing_fn_span(src, cursor_span.start);
            if let Ok(tokens) = lex(src) {
                for tok in tokens {
                    if let TokenKind::Ident(n) = tok.kind
                        && n == name
                        && scope.is_none_or(|s| tok.span.start >= s.start && tok.span.end <= s.end)
                    {
                        hits.push((uri.to_string(), tok.span));
                    }
                }
            }
        }
        return hits;
    }

    for (doc_uri, src) in &state.raw_docs {
        if let Ok(tokens) = lex(src) {
            for tok in tokens {
                if let TokenKind::Ident(n) = tok.kind
                    && n == name
                {
                    hits.push((doc_uri.clone(), tok.span));
                }
            }
        }
    }
    hits
}

fn is_declaration_token(src: &str, span: Span, name: &str) -> bool {
    let Ok(tokens) = lex(src) else {
        return false;
    };
    for (idx, tok) in tokens.iter().enumerate() {
        if tok.span == span && matches!(&tok.kind, TokenKind::Ident(n) if n == name) {
            let prev = idx.checked_sub(1).map(|i| &tokens[i].kind);
            if matches!(
                prev,
                Some(
                    TokenKind::Kw(Keyword::Fn)
                        | TokenKind::Kw(Keyword::Struct)
                        | TokenKind::Kw(Keyword::Enum)
                        | TokenKind::Kw(Keyword::Spec)
                        | TokenKind::Kw(Keyword::Type)
                        | TokenKind::Kw(Keyword::Const)
                        | TokenKind::Kw(Keyword::Pool)
                        | TokenKind::Kw(Keyword::Let)
                )
            ) {
                return true;
            }
            if matches!(prev, Some(TokenKind::Kw(Keyword::Mut)))
                && idx >= 2
                && matches!(tokens[idx - 2].kind, TokenKind::Kw(Keyword::Let))
            {
                return true;
            }
            return false;
        }
    }
    false
}

pub fn build_references(
    state: &LspState,
    uri: &str,
    pos: (usize, usize),
    params: Option<&JsonVal>,
) -> JsonVal {
    let Some(src) = state.raw_docs.get(uri) else {
        return JsonVal::Array(vec![]);
    };
    let Some((word, cursor_span)) = ident_token_at(src, pos.0, pos.1) else {
        return JsonVal::Array(vec![]);
    };
    let include_decl = params
        .and_then(|p| json_obj_get(p, "context"))
        .and_then(|c| json_obj_get(c, "includeDeclaration"))
        .and_then(json_bool)
        .unwrap_or(true);

    let hits = collect_identifier_occurrences(state, uri, &word, cursor_span);
    let mut locs = Vec::new();
    for (doc_uri, sp) in hits {
        if let Some(doc_src) = state.raw_docs.get(&doc_uri) {
            if !include_decl && is_declaration_token(doc_src, sp, &word) {
                continue;
            }
            let map = EditorMap::new(&doc_uri, doc_src);
            locs.push(make_location(&doc_uri, sp, &map));
        }
    }
    JsonVal::Array(locs)
}

pub fn build_prepare_rename(state: &LspState, uri: &str, pos: (usize, usize)) -> JsonVal {
    let Some(src) = state.raw_docs.get(uri) else {
        return JsonVal::Null;
    };
    let Some((word, span)) = ident_token_at(src, pos.0, pos.1) else {
        return JsonVal::Null;
    };
    let map = EditorMap::new(uri, src);
    let mut o = BTreeMap::new();
    o.insert("range".into(), span_to_lsp_range(span, &map));
    o.insert("placeholder".into(), JsonVal::Str(word));
    JsonVal::Object(o)
}

fn is_valid_trout_ident(name: &str) -> bool {
    if name.is_empty() || Keyword::from_ident(name).is_some() {
        return false;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub fn build_rename(
    state: &LspState,
    uri: &str,
    pos: (usize, usize),
    new_name: &str,
) -> Result<JsonVal, String> {
    if !is_valid_trout_ident(new_name) {
        return Err(format!(
            "cannot rename to `{new_name}`: must be a valid non-keyword Trout identifier"
        ));
    }
    let Some(src) = state.raw_docs.get(uri) else {
        return Err(format!("document not found: `{uri}`"));
    };
    let Some((old_name, cursor_span)) = ident_token_at(src, pos.0, pos.1) else {
        return Err("no renameable identifier at cursor position".into());
    };

    let hits = collect_identifier_occurrences(state, uri, &old_name, cursor_span);
    let mut by_uri: BTreeMap<String, Vec<JsonVal>> = BTreeMap::new();
    for (doc_uri, sp) in hits {
        if let Some(doc_src) = state.raw_docs.get(&doc_uri) {
            let map = EditorMap::new(&doc_uri, doc_src);
            let mut edit = BTreeMap::new();
            edit.insert("range".into(), span_to_lsp_range(sp, &map));
            edit.insert("newText".into(), JsonVal::Str(new_name.to_string()));
            by_uri
                .entry(doc_uri)
                .or_default()
                .push(JsonVal::Object(edit));
        }
    }

    let mut changes = BTreeMap::new();
    for (doc_uri, edits) in by_uri {
        changes.insert(doc_uri, JsonVal::Array(edits));
    }
    let mut ws_edit = BTreeMap::new();
    ws_edit.insert("changes".into(), JsonVal::Object(changes));
    Ok(JsonVal::Object(ws_edit))
}

// -----------------------------------------------------------------------------
// Quick-Fix Code Actions (`textDocument/codeAction`)
// -----------------------------------------------------------------------------

fn find_fn_sig_containing_offset(ast: &SourceFile, offset: usize) -> Option<&FnSig> {
    for item in &ast.items {
        match &item.kind {
            TopItemKind::Fn(d) | TopItemKind::GhostFn(d) => {
                let sp = d.sig.span.merge(d.body.span);
                if offset >= sp.start && offset <= sp.end {
                    return Some(&d.sig);
                }
            }
            TopItemKind::Impl(imp) => {
                for m in &imp.members {
                    if let ImplMemberKind::Fn(d) | ImplMemberKind::GhostFn(d) = &m.kind {
                        let sp = d.sig.span.merge(d.body.span);
                        if offset >= sp.start && offset <= sp.end {
                            return Some(&d.sig);
                        }
                    }
                }
            }
            TopItemKind::ExternBlock(eb) => {
                for sig in &eb.fns {
                    if offset >= sig.span.start && offset <= sig.span.end {
                        return Some(sig);
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn find_fn_sig_by_symbol<'a>(ast: &'a SourceFile, symbol: &str) -> Option<&'a FnSig> {
    let bare = symbol.rsplit("::").next().unwrap_or(symbol);
    for item in &ast.items {
        match &item.kind {
            TopItemKind::Fn(d) | TopItemKind::GhostFn(d) if d.sig.name == bare => {
                return Some(&d.sig);
            }
            TopItemKind::Impl(imp) => {
                let prefix = imp.path.display_str();
                for m in &imp.members {
                    if let ImplMemberKind::Fn(d) | ImplMemberKind::GhostFn(d) = &m.kind
                        && (d.sig.name == bare
                            || format!("{prefix}::{}", d.sig.name) == symbol
                            || trout_check::callable_keys::member_symbol(imp, &d.sig.name)
                                == symbol)
                    {
                        return Some(&d.sig);
                    }
                }
            }
            TopItemKind::ExternBlock(eb) => {
                for sig in &eb.fns {
                    if sig.name == bare {
                        return Some(sig);
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn effect_insertion_point(src: &str, sig: &FnSig) -> Option<(usize, bool)> {
    if let Some(last) = sig.effects.last() {
        return Some((last.span.end, true));
    }
    if let Some(ret) = &sig.ret_type {
        return Some((ret.span.end, false));
    }
    // Find closing `)` of parameter list starting at `sig.span.start`
    let bytes = src.as_bytes();
    let mut i = sig.span.start.min(bytes.len());
    let mut depth = 0usize;
    let mut saw_open = false;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => {
                depth += 1;
                saw_open = true;
            }
            b')' if saw_open => {
                depth -= 1;
                if depth == 0 {
                    return Some((i + 1, false));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn make_single_edit_code_action(
    title: String,
    kind: &str,
    uri: &str,
    insert_span: Span,
    new_text: String,
    map: &EditorMap,
) -> JsonVal {
    let mut edit = BTreeMap::new();
    edit.insert("range".into(), span_to_lsp_range(insert_span, map));
    edit.insert("newText".into(), JsonVal::Str(new_text));

    let mut changes = BTreeMap::new();
    changes.insert(uri.to_string(), JsonVal::Array(vec![JsonVal::Object(edit)]));

    let mut ws_edit = BTreeMap::new();
    ws_edit.insert("changes".into(), JsonVal::Object(changes));

    let mut action = BTreeMap::new();
    action.insert("title".into(), JsonVal::Str(title));
    action.insert("kind".into(), JsonVal::Str(kind.into()));
    action.insert("edit".into(), JsonVal::Object(ws_edit));
    JsonVal::Object(action)
}

fn extract_backticked_between<'a>(msg: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = msg.split_once(prefix)?.1;
    let end = rest.find('`')?;
    Some(&rest[..end])
}

fn effect_clause_for_diag(code: &str, message: &str) -> Option<String> {
    match code {
        "E0311" => {
            // "allocating in stack pool `p` requires `! Alloc(p)` in function effect set"
            let eff = extract_backticked_between(message, "requires `! ")?;
            Some(eff.to_string())
        }
        "E0312" => Some("Mem".to_string()),
        "E0314" => Some("FFI".to_string()),
        "E0315" => Some("Async".to_string()),
        "E0316" => {
            // "call to foo requires ! Net"
            let rest = message.split_once("requires ! ")?.1;
            let eff = rest.split_whitespace().next()?;
            Some(eff.trim_end_matches(['`', '.']).to_string())
        }
        _ => None,
    }
}

pub fn build_code_actions(
    state: &LspState,
    uri: &str,
    raw_uri: &str,
    params: Option<&JsonVal>,
) -> JsonVal {
    let Some(src) = state.raw_docs.get(uri) else {
        return JsonVal::Array(vec![]);
    };
    let Ok(ast) = parse_source(src) else {
        return JsonVal::Array(vec![]);
    };
    let map = EditorMap::new(uri, src);
    let req_range = parse_lsp_range(params);

    let mut actions = Vec::new();
    let mut seen_titles = BTreeSet::new();

    // Collect diagnostics from both live checker and client `context.diagnostics`
    let mut diag_items: Vec<(String, String, Option<String>, usize)> = Vec::new();
    let checked = state.db.check(CheckOptions::default());
    for d in &checked.diagnostics {
        let lc = map.line_col(d.span.start);
        let (line, col) = (lc.line.saturating_sub(1), lc.col.saturating_sub(1));
        if pos_in_range(line, col, req_range) {
            diag_items.push((
                d.code.to_string(),
                d.message.clone(),
                Some(d.symbol.clone()),
                d.span.start,
            ));
        }
    }
    if let Some(JsonVal::Array(ctx_diags)) = params
        .and_then(|p| json_obj_get(p, "context"))
        .and_then(|c| json_obj_get(c, "diagnostics"))
    {
        for cd in ctx_diags {
            let code = json_obj_get(cd, "code")
                .and_then(json_str)
                .unwrap_or("")
                .to_string();
            let message = json_obj_get(cd, "message")
                .and_then(json_str)
                .unwrap_or("")
                .to_string();
            let line = json_obj_get(cd, "range")
                .and_then(|r| json_obj_get(r, "start"))
                .and_then(|s| json_obj_get(s, "line"))
                .and_then(json_int)
                .unwrap_or(0)
                .max(0) as usize;
            let col = json_obj_get(cd, "range")
                .and_then(|r| json_obj_get(r, "start"))
                .and_then(|s| json_obj_get(s, "character"))
                .and_then(json_int)
                .unwrap_or(0)
                .max(0) as usize;
            let offset = lsp_pos_to_offset(src, line, col);
            diag_items.push((code, message, None, offset));
        }
    }

    for (code, message, sym_opt, offset) in diag_items {
        let sig = find_fn_sig_containing_offset(&ast, offset).or_else(|| {
            sym_opt
                .as_deref()
                .and_then(|s| find_fn_sig_by_symbol(&ast, s))
        });
        let Some(sig) = sig else {
            continue;
        };

        if let Some(eff_text) = effect_clause_for_diag(&code, &message)
            && let Some((ins_offset, has_existing_effects)) = effect_insertion_point(src, sig)
        {
            let title = format!("Add `! {eff_text}` effect to `{}`", sig.name);
            if seen_titles.insert(title.clone()) {
                let new_text = if has_existing_effects {
                    format!(", {eff_text}")
                } else {
                    format!(" ! {eff_text}")
                };
                actions.push(make_single_edit_code_action(
                    title,
                    "quickfix",
                    raw_uri,
                    Span::new(ins_offset, ins_offset),
                    new_text,
                    &map,
                ));
            }
        } else if code == "E0310"
            && let Some(pool_name) = extract_backticked_between(&message, "stack pool `")
        {
            for p in &sig.params {
                if let Param::Named {
                    mode: ParamMode::In,
                    name,
                    ty: ParamType::StackPool,
                    span,
                } = p
                    && name == pool_name
                {
                    let title = format!("Mark pool parameter `{pool_name}` as `mut`");
                    if seen_titles.insert(title.clone()) {
                        actions.push(make_single_edit_code_action(
                            title,
                            "quickfix",
                            raw_uri,
                            Span::new(span.start, span.start),
                            "mut ".into(),
                            &map,
                        ));
                    }
                }
            }
        }
    }

    // Also offer `source.format` if document differs from canonical `trout fmt`
    if let JsonVal::Array(fmt_edits) = build_formatting_edits(&state.raw_docs, uri)
        && !fmt_edits.is_empty()
    {
        let mut changes = BTreeMap::new();
        changes.insert(raw_uri.to_string(), JsonVal::Array(fmt_edits));
        let mut ws_edit = BTreeMap::new();
        ws_edit.insert("changes".into(), JsonVal::Object(changes));

        let mut action = BTreeMap::new();
        action.insert(
            "title".into(),
            JsonVal::Str("Format document with trout fmt".into()),
        );
        action.insert("kind".into(), JsonVal::Str("source.format".into()));
        action.insert("edit".into(), JsonVal::Object(ws_edit));
        actions.push(JsonVal::Object(action));
    }

    JsonVal::Array(actions)
}

/// Adds `tier` and `certHash` for a verdict that carries a certificate. A verdict without
/// one reports tier `none` and no `certHash`, as the CLI and MCP do.
fn insert_cert_fields(o: &mut BTreeMap<String, JsonVal>, overall: &ProofStatus) {
    if let Some(cert) = overall.cert() {
        o.insert("tier".into(), JsonVal::Str(cert.tier.as_str().into()));
        o.insert("certHash".into(), JsonVal::Str(cert.hash.clone()));
    } else {
        o.insert("tier".into(), JsonVal::Str("none".into()));
    }
}

#[cfg(test)]
mod cert_tests {
    use super::*;
    use trout_kernel::ProofTier;

    #[test]
    fn certless_proven_status_entry_has_no_cert_keys() {
        let mut o = BTreeMap::new();
        insert_cert_fields(&mut o, &ProofStatus::proven_without_certificate());
        assert!(!o.contains_key("certHash"));
        assert!(matches!(o.get("tier"), Some(JsonVal::Str(t)) if t == "none"));
    }

    fn report_with(status: ProofStatus) -> VerificationReport {
        VerificationReport {
            symbol: "f".into(),
            spec_closure_hash: "sha256:s".into(),
            obligations: vec![trout_verify::ObligationResult {
                code: "V0104",
                kind: "postcondition_proven",
                message: String::new(),
                span: trout_syntax::span::Span::default(),
                contract_span: None,
                status: status.clone(),
            }],
            overall: status,
            spec_gap: None,
            package: String::new(),
        }
    }

    #[test]
    fn certless_badge_says_no_certificate_was_produced() {
        let (_, detail) =
            proof_badge_for_report(&report_with(ProofStatus::proven_without_certificate()));
        assert!(detail.contains("no certificate was produced"));
        let certified = ProofStatus::proven("sha256:x", ProofTier::Tier0Builtin, "sha256:k");
        let (_, detail) = proof_badge_for_report(&report_with(certified));
        assert!(!detail.contains("no certificate"));
    }

    #[test]
    fn certified_proven_status_entry_keeps_cert_keys() {
        let mut o = BTreeMap::new();
        let s = ProofStatus::proven("sha256:x", ProofTier::Tier0Builtin, "sha256:k");
        insert_cert_fields(&mut o, &s);
        assert!(o.contains_key("certHash"));
        assert!(o.contains_key("tier"));
    }
}
