//! Trout v0.1 Recursive-Descent + Pratt Parser covering Spec §2.3 EBNF.

use crate::ast::*;
use crate::lexer::{Keyword, Token, TokenKind, tokens};
use crate::span::Span;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub code: &'static str,
    pub message: String,
    pub span: Span,
}

pub fn parse_source(src: &str) -> Result<SourceFile, ParseError> {
    let mut input = tokens(src);
    let mut lexer_error = None;
    let stream = input.by_ref().map(|result| {
        result.unwrap_or_else(|error| {
            let span = error.span;
            lexer_error = Some(error);
            Token {
                kind: TokenKind::Eof,
                span,
                newline_before: false,
                leading_comments: Vec::new(),
            }
        })
    });
    let result = Parser::new(stream).parse_file();
    // Lexical errors take precedence, even when a syntax error stopped parsing early.
    if result.is_err() && lexer_error.is_none() {
        lexer_error = input.find_map(Result::err);
    }
    match lexer_error {
        Some(error) => Err(ParseError {
            code: error.code,
            message: error.message,
            span: error.span,
        }),
        None => result,
    }
}

struct Parser<I> {
    input: I,
    lookahead: std::collections::VecDeque<Token>,
    previous_span: Span,
}

impl<I: Iterator<Item = Token>> Parser<I> {
    fn new(mut input: I) -> Self {
        let first = input.next().expect("lexer supplies EOF");
        Self {
            input,
            lookahead: std::collections::VecDeque::from([first]),
            previous_span: Span::default(),
        }
    }

    fn peek(&self) -> &Token {
        &self.lookahead[0]
    }

    fn peek_nth(&mut self, n: usize) -> &Token {
        while self.lookahead.len() <= n {
            let Some(token) = self.input.next() else {
                break;
            };
            self.lookahead.push_back(token);
        }
        &self.lookahead[n.min(self.lookahead.len() - 1)]
    }

    fn bump(&mut self) -> Token {
        if self.peek().kind == TokenKind::Eof {
            return self.peek().clone();
        }
        let token = self.lookahead.pop_front().expect("current token");
        if self.lookahead.is_empty() {
            self.lookahead
                .push_back(self.input.next().expect("lexer supplies EOF"));
        }
        self.previous_span = token.span;
        token
    }

    fn at(&self, kind: &TokenKind) -> bool {
        &self.peek().kind == kind
    }

    fn at_kw(&self, kw: Keyword) -> bool {
        matches!(self.peek().kind, TokenKind::Kw(k) if k == kw)
    }

    fn eat(&mut self, kind: &TokenKind) -> bool {
        if self.at(kind) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn eat_kw(&mut self, kw: Keyword) -> bool {
        if self.at_kw(kw) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, kind: &TokenKind, expected: &str) -> Result<Token, ParseError> {
        if self.at(kind) {
            Ok(self.bump())
        } else {
            Err(ParseError {
                code: "E0101",
                message: format!("expected {expected}, found {:?}", self.peek().kind),
                span: self.peek().span,
            })
        }
    }

    fn expect_kw(&mut self, kw: Keyword) -> Result<Token, ParseError> {
        if self.at_kw(kw) {
            Ok(self.bump())
        } else {
            Err(ParseError {
                code: "E0101",
                message: format!(
                    "expected keyword `{}`, found {:?}",
                    kw.as_str(),
                    self.peek().kind
                ),
                span: self.peek().span,
            })
        }
    }

    fn expect_ident(&mut self) -> Result<(String, Span), ParseError> {
        let token = self.bump();
        match token.kind {
            TokenKind::Ident(name) => Ok((name, token.span)),
            other => Err(ParseError {
                code: "E0102",
                message: format!("expected identifier, found {other:?}"),
                span: token.span,
            }),
        }
    }

    // The scoped worker API uses the contextual async-scope keyword as a function name.
    fn function_name(&mut self) -> Result<(String, Span), ParseError> {
        if self.at_kw(Keyword::Scope) {
            return Ok(("scope".into(), self.bump().span));
        }
        self.expect_ident()
    }

    fn take_comments(&mut self) -> Vec<String> {
        std::mem::take(&mut self.lookahead[0].leading_comments)
    }

    fn parse_file(&mut self) -> Result<SourceFile, ParseError> {
        let mut imports = Vec::new();
        let mut items = Vec::new();

        while !self.at(&TokenKind::Eof) {
            if self.at_kw(Keyword::Use)
                || (self.at_kw(Keyword::Pub)
                    && self.peek_nth(1).kind == TokenKind::Kw(Keyword::Use))
            {
                let comments = self.take_comments();
                self.parse_import(&mut imports, comments)?;
            } else {
                items.push(self.parse_top_item()?);
            }
        }
        let trailing_comments = self.take_comments();
        Ok(SourceFile {
            origin: None,
            unbound_values: None,
            local_values: Default::default(),
            lock_reads: Default::default(),
            std_module: None,
            bundled_std: false,
            package_id: None,
            imports,
            items,
            trailing_comments,
        })
    }

    fn parse_import(
        &mut self,
        out: &mut Vec<Import>,
        mut comments: Vec<String>,
    ) -> Result<(), ParseError> {
        let start = self.peek().span;
        let reexport = self.eat_kw(Keyword::Pub);
        comments.extend(self.take_comments());
        self.expect_kw(Keyword::Use)?;
        comments.extend(self.take_comments());
        let prefix = self.parse_path_until_group(Some(&mut comments))?;
        if !self.at(&TokenKind::ColonColon) {
            let (alias, end) = self.import_alias(prefix.span, &mut comments)?;
            out.push(Import {
                group: None,
                reexport,
                resolved: None,
                comments,
                path: prefix,
                alias,
                span: start.merge(end),
            });
        } else {
            comments.extend(self.take_comments());
            self.bump();
            comments.extend(self.take_comments());
            self.expect(&TokenKind::LBrace, "`{`")?;
            let first = out.len();
            loop {
                let mut member_comments = self.take_comments();
                let (name, name_span) = self.function_name()?;
                let (alias, end) = self.import_alias(name_span, &mut member_comments)?;
                if self.at(&TokenKind::Comma) {
                    member_comments.extend(self.take_comments());
                }
                let mut path = prefix.clone();
                path.segments.push(PathSegment {
                    name,
                    sep: PathSep::ColonColon,
                });
                // Only the leaf is contiguous with its alias in the source text.
                path.span = name_span;
                out.push(Import {
                    group: None,
                    reexport,
                    resolved: None,
                    comments: member_comments,
                    path,
                    alias,
                    span: name_span.merge(end),
                });
                if !self.eat(&TokenKind::Comma) || self.at(&TokenKind::RBrace) {
                    break;
                }
            }
            let trailing_comments = self.take_comments();
            let end = self
                .expect(&TokenKind::RBrace, "`,` or `}` in import group")?
                .span;
            let group = std::sync::Arc::new(ImportGroup {
                prefix,
                span: start.merge(end),
                comments,
                trailing_comments,
            });
            for member in &mut out[first..] {
                member.group = Some(group.clone());
            }
        }
        self.eat(&TokenKind::Semi);
        Ok(())
    }

    fn import_alias(
        &mut self,
        end: Span,
        comments: &mut Vec<String>,
    ) -> Result<(Option<String>, Span), ParseError> {
        if self.at_kw(Keyword::As) {
            comments.extend(self.take_comments());
            self.bump();
            comments.extend(self.take_comments());
            let (name, span) = self.expect_ident()?;
            Ok((Some(name), span))
        } else {
            Ok((None, end))
        }
    }

    fn parse_path(&mut self) -> Result<Path, ParseError> {
        self.parse_path_until_group(None)
    }

    fn parse_path_until_group(
        &mut self,
        mut import_comments: Option<&mut Vec<String>>,
    ) -> Result<Path, ParseError> {
        let (first, first_span) = self.expect_ident()?;
        let mut segments = vec![PathSegment {
            name: first,
            sep: PathSep::None,
        }];
        let mut span = first_span;

        loop {
            if self.at(&TokenKind::ColonColon) {
                if import_comments.is_some() && self.peek_nth(1).kind == TokenKind::LBrace {
                    break;
                }
                if let Some(c) = &mut import_comments {
                    c.extend(self.take_comments());
                }
                self.bump();
                if let Some(c) = &mut import_comments {
                    c.extend(self.take_comments());
                }
                let (name, seg_span) = self.function_name()?;
                span = span.merge(seg_span);
                segments.push(PathSegment {
                    name,
                    sep: PathSep::ColonColon,
                });
            } else if self.at(&TokenKind::Dot)
                && matches!(self.peek_nth(1).kind, TokenKind::Ident(_))
            {
                if let Some(c) = &mut import_comments {
                    c.extend(self.take_comments());
                }
                self.bump();
                if let Some(c) = &mut import_comments {
                    c.extend(self.take_comments());
                }
                let (name, seg_span) = self.expect_ident()?;
                span = span.merge(seg_span);
                segments.push(PathSegment {
                    name,
                    sep: PathSep::Dot,
                });
            } else {
                break;
            }
        }

        Ok(Path { segments, span })
    }

    fn parse_attrs(&mut self) -> Result<Vec<Attr>, ParseError> {
        let mut attrs = Vec::new();
        while self.at(&TokenKind::At) {
            let start = self.bump().span;
            let (name, name_span) = self.expect_ident()?;
            let mut end = name_span;
            let mut args = Vec::new();
            if self.eat(&TokenKind::LParen) {
                while !self.at(&TokenKind::RParen) && !self.at(&TokenKind::Eof) {
                    args.push(self.parse_expr(true)?);
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
                end = self.expect(&TokenKind::RParen, "`)`")?.span;
            }
            attrs.push(Attr {
                name,
                args,
                span: start.merge(end),
            });
        }
        Ok(attrs)
    }

    fn parse_visibility(&mut self) -> Result<Visibility, ParseError> {
        if !self.eat_kw(Keyword::Pub) {
            return Ok(Visibility::Module);
        }
        if !self.eat(&TokenKind::LParen) {
            return Ok(Visibility::Public);
        }
        let (name, span) = self.expect_ident()?;
        if name != "package" {
            return Err(ParseError {
                code: "E0101",
                message: "expected `package` in visibility modifier".into(),
                span,
            });
        }
        self.expect(&TokenKind::RParen, "`)`")?;
        Ok(Visibility::Package)
    }

    fn parse_top_item(&mut self) -> Result<TopItem, ParseError> {
        let comments = self.take_comments();
        let start = self.peek().span;
        let attrs = self.parse_attrs()?;
        let visibility = self.parse_visibility()?;

        let kind = if self.at_kw(Keyword::Spec) {
            TopItemKind::Spec(self.parse_spec_decl()?)
        } else if self.at_kw(Keyword::Impl) {
            TopItemKind::Impl(self.parse_impl_decl()?)
        } else if self.at_kw(Keyword::Ghost) {
            self.bump();
            TopItemKind::GhostFn(self.parse_fn_decl()?)
        } else if self.at_kw(Keyword::Fn) {
            TopItemKind::Fn(self.parse_fn_decl()?)
        } else if self.at_kw(Keyword::Struct) {
            TopItemKind::Struct(self.parse_struct_decl()?)
        } else if self.at_kw(Keyword::Enum) {
            TopItemKind::Enum(self.parse_enum_decl()?)
        } else if self.at_kw(Keyword::Type) {
            TopItemKind::TypeAlias(self.parse_type_alias()?)
        } else if self.at_kw(Keyword::Const) {
            TopItemKind::Const(self.parse_const_decl()?)
        } else if self.at_kw(Keyword::Trusted) {
            TopItemKind::ExternBlock(self.parse_extern_block()?)
        } else {
            return Err(ParseError {
                code: "E0103",
                message: format!("unexpected token at top level: {:?}", self.peek().kind),
                span: self.peek().span,
            });
        };

        let end = self.previous_span;
        Ok(TopItem {
            comments,
            attrs,
            visibility,
            kind,
            span: start.merge(end),
        })
    }

    fn parse_spec_decl(&mut self) -> Result<SpecDecl, ParseError> {
        self.expect_kw(Keyword::Spec)?;
        let path = self.parse_path()?;
        let generics = if self.at(&TokenKind::LBracket) {
            self.parse_generic_params()?
        } else {
            Vec::new()
        };
        let mut bounds = Vec::new();
        if self.eat(&TokenKind::Colon) {
            loop {
                bounds.push(self.parse_path()?);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        }
        self.expect(&TokenKind::LBrace, "`{`")?;
        let mut members = Vec::new();
        while !self.at(&TokenKind::RBrace) && !self.at(&TokenKind::Eof) {
            let comments = self.take_comments();
            let start = self.peek().span;
            if self.at_kw(Keyword::Use) {
                let mut imports = Vec::new();
                self.parse_import(&mut imports, comments)?;
                members.extend(imports.into_iter().map(|imp| SpecMember {
                    comments: Vec::new(),
                    attrs: Vec::new(),
                    visibility: Visibility::Module,
                    span: imp.span,
                    kind: SpecMemberKind::Import(imp),
                }));
                continue;
            }
            let attrs = self.parse_attrs()?;
            let visibility = self.parse_visibility()?;
            let kind = if self.at_kw(Keyword::Ghost) {
                self.bump();
                SpecMemberKind::GhostFn(self.parse_fn_decl()?)
            } else if self.at_kw(Keyword::Fn) {
                SpecMemberKind::FnSig(self.parse_fn_sig()?)
            } else if self.at_kw(Keyword::Struct) {
                SpecMemberKind::Struct(self.parse_struct_decl()?)
            } else if self.at_kw(Keyword::Enum) {
                SpecMemberKind::Enum(self.parse_enum_decl()?)
            } else if self.at_kw(Keyword::Type) {
                SpecMemberKind::TypeAlias(self.parse_type_alias()?)
            } else if self.at_kw(Keyword::Const) {
                SpecMemberKind::Const(self.parse_const_decl()?)
            } else {
                return Err(ParseError {
                    code: "E0104",
                    message: format!("unexpected token in spec block: {:?}", self.peek().kind),
                    span: self.peek().span,
                });
            };
            let end = self.previous_span;
            members.push(SpecMember {
                comments,
                attrs,
                visibility,
                kind,
                span: start.merge(end),
            });
        }
        self.expect(&TokenKind::RBrace, "`}`")?;
        Ok(SpecDecl {
            resolved_ghosts: Vec::new(),
            path,
            generics,
            bounds,
            members,
        })
    }

    fn parse_impl_decl(&mut self) -> Result<ImplDecl, ParseError> {
        self.expect_kw(Keyword::Impl)?;
        let generics = if self.at(&TokenKind::LBracket) {
            self.parse_generic_params()?
        } else {
            Vec::new()
        };
        let path = self.parse_path()?;
        let (path_args, _) = self.parse_type_args(path.span)?;
        let for_type = if self.eat_kw(Keyword::For) {
            Some(self.parse_type()?)
        } else {
            None
        };
        self.expect(&TokenKind::LBrace, "`{`")?;
        let mut members = Vec::new();
        while !self.at(&TokenKind::RBrace) && !self.at(&TokenKind::Eof) {
            let comments = self.take_comments();
            let start = self.peek().span;
            if self.at_kw(Keyword::Use) {
                let mut imports = Vec::new();
                self.parse_import(&mut imports, comments)?;
                members.extend(imports.into_iter().map(|imp| ImplMember {
                    comments: Vec::new(),
                    attrs: Vec::new(),
                    visibility: Visibility::Module,
                    span: imp.span,
                    kind: ImplMemberKind::Import(imp),
                }));
                continue;
            }
            let attrs = self.parse_attrs()?;
            let visibility = self.parse_visibility()?;
            let mut kind = if self.at_kw(Keyword::Ghost) {
                self.bump();
                ImplMemberKind::GhostFn(self.parse_fn_decl()?)
            } else if self.at_kw(Keyword::Fn) {
                ImplMemberKind::Fn(self.parse_fn_decl()?)
            } else if self.at_kw(Keyword::Const) {
                ImplMemberKind::Const(self.parse_const_decl()?)
            } else {
                return Err(ParseError {
                    code: "E0105",
                    message: format!("unexpected token in impl block: {:?}", self.peek().kind),
                    span: self.peek().span,
                });
            };
            if let ImplMemberKind::Fn(f) | ImplMemberKind::GhostFn(f) = &mut kind {
                if let Some(g) = f
                    .sig
                    .generics
                    .iter()
                    .find(|g| generics.iter().any(|outer| outer.name == g.name))
                {
                    return Err(ParseError {
                        code: "E0105",
                        message: format!(
                            "generic parameter `{}` is already bound by the impl",
                            g.name
                        ),
                        span: g.span,
                    });
                }
                f.sig.inherited_generics = generics.len();
                f.sig.generics.extend_from_slice(&generics);
            }
            let end = self.previous_span;
            members.push(ImplMember {
                comments,
                attrs,
                visibility,
                kind,
                span: start.merge(end),
            });
        }
        self.expect(&TokenKind::RBrace, "`}`")?;
        Ok(ImplDecl {
            generics,
            path,
            path_args,
            for_type,
            members,
        })
    }

    fn parse_extern_block(&mut self) -> Result<ExternBlock, ParseError> {
        self.expect_kw(Keyword::Trusted)?;
        self.expect_kw(Keyword::Extern)?;
        let abi = match &self.peek().kind {
            TokenKind::StringLit(s) => {
                let s = s.clone();
                self.bump();
                s
            }
            other => {
                return Err(ParseError {
                    code: "E0106",
                    message: format!("expected ABI string literal, found {other:?}"),
                    span: self.peek().span,
                });
            }
        };
        self.expect(&TokenKind::LBrace, "`{`")?;
        let mut fns = Vec::new();
        let mut visibility = std::collections::BTreeMap::new();
        let mut link_attrs = Vec::new();
        let mut blocking_attrs = Vec::new();
        while !self.at(&TokenKind::RBrace) && !self.at(&TokenKind::Eof) {
            let (link, blocking) = self.parse_link_name()?;
            link_attrs.push(link);
            blocking_attrs.push(blocking);
            let vis = self.parse_visibility()?;
            let sig = self.parse_fn_sig()?;
            if vis != Visibility::Module {
                visibility.insert(sig.span.start, vis);
            }
            fns.push(sig);
        }
        self.expect(&TokenKind::RBrace, "`}`")?;
        Ok(ExternBlock {
            visibility,
            abi,
            fns,
            link_names: Default::default(),
            link_attrs,
            blocking_attrs,
        })
    }

    /// The optional `@link_name("c_symbol")` and `@blocking` attributes, the only ones an
    /// extern function takes.
    fn parse_link_name(&mut self) -> Result<(Option<String>, bool), ParseError> {
        let mut link = None;
        let mut blocking = false;
        for attr in self.parse_attrs()? {
            if attr.name == "blocking" {
                if !attr.args.is_empty() || std::mem::replace(&mut blocking, true) {
                    return Err(ParseError {
                        code: "E0106",
                        message: "`@blocking` takes no arguments and may be given once".into(),
                        span: attr.span,
                    });
                }
                continue;
            }
            let symbol = match (attr.name.as_str(), attr.args.as_slice()) {
                (
                    "link_name",
                    [
                        Expr {
                            kind: ExprKind::StringLit(s),
                            ..
                        },
                    ],
                ) => s.clone(),
                ("link_name", _) => {
                    return Err(ParseError {
                        code: "E0106",
                        message:
                            "`@link_name` takes one string literal: `@link_name(\"c_symbol\")`"
                                .into(),
                        span: attr.span,
                    });
                }
                _ => {
                    return Err(ParseError {
                        code: "E0106",
                        message: format!(
                            "`@{}` is not allowed on a `trusted extern` function",
                            attr.name
                        ),
                        span: attr.span,
                    });
                }
            };
            let mut chars = symbol.chars();
            let valid = chars
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
            if !valid || link.replace(symbol).is_some() {
                return Err(ParseError {
                    code: "E0106",
                    message: "`@link_name` must be given once and name a C identifier".into(),
                    span: attr.span,
                });
            }
        }
        Ok((link, blocking))
    }

    fn parse_generic_params(&mut self) -> Result<Vec<GenericParam>, ParseError> {
        self.expect(&TokenKind::LBracket, "`[`")?;
        let mut params = Vec::new();
        while !self.at(&TokenKind::RBracket) && !self.at(&TokenKind::Eof) {
            let start = self.peek().span;
            let is_effect = self.eat(&TokenKind::Bang);
            let (name, mut end) = self.expect_ident()?;
            let mut bounds = Vec::new();
            if self.eat(&TokenKind::Colon) {
                loop {
                    let b = self.parse_path()?;
                    end = b.span;
                    bounds.push(b);
                    if !self.eat(&TokenKind::Plus) {
                        break;
                    }
                }
            }
            params.push(GenericParam {
                is_effect,
                name,
                bounds,
                span: start.merge(end),
            });
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RBracket, "`]`")?;
        Ok(params)
    }

    fn parse_fn_sig(&mut self) -> Result<FnSig, ParseError> {
        let start = self.expect_kw(Keyword::Fn)?.span;
        let (name, _) = self.function_name()?;
        let generics = if self.at(&TokenKind::LBracket) {
            self.parse_generic_params()?
        } else {
            Vec::new()
        };
        self.expect(&TokenKind::LParen, "`(`")?;
        let mut params = Vec::new();
        while !self.at(&TokenKind::RParen) && !self.at(&TokenKind::Eof) {
            let p_start = self.peek().span;
            let mode = if self.eat_kw(Keyword::Mut) {
                ParamMode::Mut
            } else if self.eat_kw(Keyword::Move) {
                ParamMode::Move
            } else {
                ParamMode::In
            };
            if self.eat_kw(Keyword::SelfKw) {
                let p_end = self.previous_span;
                params.push(Param::Receiver {
                    mode,
                    span: p_start.merge(p_end),
                });
            } else {
                let (pname, _) = self.expect_ident()?;
                self.expect(&TokenKind::Colon, "`:`")?;
                let (ty, p_end) = if self.eat(&TokenKind::At) {
                    let (kw, sp) = self.expect_ident()?;
                    if kw != "stack" {
                        return Err(ParseError {
                            code: "E0107",
                            message: format!("expected `@stack`, found `@{kw}`"),
                            span: sp,
                        });
                    }
                    (ParamType::StackPool, sp)
                } else {
                    let t = self.parse_type()?;
                    let sp = t.span;
                    (ParamType::Type(t), sp)
                };
                params.push(Param::Named {
                    mode,
                    name: pname,
                    ty,
                    span: p_start.merge(p_end),
                });
            }
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        let mut end = self.expect(&TokenKind::RParen, "`)`")?.span;

        let ret_type = if self.eat(&TokenKind::Arrow) {
            let t = self.parse_type()?;
            end = t.span;
            Some(t)
        } else {
            None
        };

        let effects = if self.at(&TokenKind::Bang) {
            let effs = self.parse_effects()?;
            if let Some(last) = effs.last() {
                end = last.span;
            }
            effs
        } else {
            Vec::new()
        };

        let contracts = self.parse_contracts()?;
        if let Some(last) = contracts.last() {
            end = last.span;
        }

        Ok(FnSig {
            name,
            generics,
            inherited_generics: 0,
            params,
            ret_type,
            effects,
            contracts,
            span: start.merge(end),
        })
    }

    fn parse_fn_decl(&mut self) -> Result<FnDecl, ParseError> {
        let sig = self.parse_fn_sig()?;
        let body = self.parse_block()?;
        Ok(FnDecl { sig, body })
    }

    fn parse_effects(&mut self) -> Result<Vec<EffectSpec>, ParseError> {
        self.expect(&TokenKind::Bang, "`!`")?;
        let mut effects = Vec::new();
        loop {
            let (name, start) = self.expect_ident()?;
            let mut end = start;
            let arg = if self.eat(&TokenKind::LParen) {
                let (a, _) = self.expect_ident()?;
                end = self.expect(&TokenKind::RParen, "`)`")?.span;
                Some(a)
            } else {
                None
            };
            effects.push(EffectSpec {
                name,
                arg,
                span: start.merge(end),
            });
            // A function-typed parameter can be followed by another argument.
            // Leave its comma to the parameter parser (including move/mut).
            if !self.at(&TokenKind::Comma)
                || !matches!(self.peek_nth(1).kind, TokenKind::Ident(_))
                || self.peek_nth(2).kind == TokenKind::Colon
            {
                break;
            }
            self.bump();
        }
        Ok(effects)
    }

    fn parse_contracts(&mut self) -> Result<Vec<ContractClause>, ParseError> {
        let mut clauses = Vec::new();
        loop {
            let kind = if self.at_kw(Keyword::Req) {
                ContractKind::Req
            } else if self.at_kw(Keyword::Ens) {
                ContractKind::Ens
            } else if self.at_kw(Keyword::Inv) {
                ContractKind::Inv
            } else if self.at_kw(Keyword::Dec) {
                ContractKind::Dec
            } else {
                break;
            };
            let start = self.bump().span;
            let expr = self.parse_expr(false)?;
            let span = start.merge(expr.span);
            clauses.push(ContractClause { kind, expr, span });
        }
        Ok(clauses)
    }

    fn parse_struct_decl(&mut self) -> Result<StructDecl, ParseError> {
        self.expect_kw(Keyword::Struct)?;
        let (name, _) = self.expect_ident()?;
        let generics = if self.at(&TokenKind::LBracket) {
            self.parse_generic_params()?
        } else {
            Vec::new()
        };
        let region = if self.eat(&TokenKind::At) {
            Some(self.expect_ident()?.0)
        } else {
            None
        };
        self.expect(&TokenKind::LBrace, "`{`")?;
        let mut fields = Vec::new();
        let mut invariants = Vec::new();
        while !self.at(&TokenKind::RBrace) && !self.at(&TokenKind::Eof) {
            if self.at_kw(Keyword::Inv) {
                let start = self.bump().span;
                let expr = self.parse_expr(false)?;
                invariants.push(ContractClause {
                    kind: ContractKind::Inv,
                    span: start.merge(expr.span),
                    expr,
                });
                continue;
            }
            let f_start = self.peek().span;
            let visibility = self.parse_visibility()?;
            let (fname, _) = self.expect_ident()?;
            self.expect(&TokenKind::Colon, "`:`")?;
            let ty = self.parse_type()?;
            let f_span = f_start.merge(ty.span);
            self.eat(&TokenKind::Comma);
            fields.push(FieldDecl {
                visibility,
                name: fname,
                ty,
                span: f_span,
            });
        }
        self.expect(&TokenKind::RBrace, "`}`")?;
        Ok(StructDecl {
            name,
            generics,
            region,
            fields,
            invariants,
        })
    }

    fn parse_enum_decl(&mut self) -> Result<EnumDecl, ParseError> {
        self.expect_kw(Keyword::Enum)?;
        let (name, _) = self.expect_ident()?;
        let generics = if self.at(&TokenKind::LBracket) {
            self.parse_generic_params()?
        } else {
            Vec::new()
        };
        let region = if self.eat(&TokenKind::At) {
            Some(self.expect_ident()?.0)
        } else {
            None
        };
        self.expect(&TokenKind::LBrace, "`{`")?;
        let mut variants = Vec::new();
        while !self.at(&TokenKind::RBrace) && !self.at(&TokenKind::Eof) {
            let (vname, start) = self.expect_ident()?;
            let mut end = start;
            let mut fields = Vec::new();
            if self.eat(&TokenKind::LParen) {
                while !self.at(&TokenKind::RParen) && !self.at(&TokenKind::Eof) {
                    fields.push(self.parse_type()?);
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
                end = self.expect(&TokenKind::RParen, "`)`")?.span;
            }
            self.eat(&TokenKind::Comma);
            variants.push(VariantDecl {
                shadows_builtin: false,
                name: vname,
                fields,
                span: start.merge(end),
            });
        }
        self.expect(&TokenKind::RBrace, "`}`")?;
        Ok(EnumDecl {
            name,
            generics,
            region,
            variants,
        })
    }

    fn parse_type_alias(&mut self) -> Result<TypeAliasDecl, ParseError> {
        self.expect_kw(Keyword::Type)?;
        let (name, _) = self.expect_ident()?;
        let generics = if self.at(&TokenKind::LBracket) {
            self.parse_generic_params()?
        } else {
            Vec::new()
        };
        let target = if self.eat(&TokenKind::Eq) {
            Some(self.parse_type()?)
        } else {
            None
        };
        Ok(TypeAliasDecl {
            name,
            generics,
            target,
        })
    }

    fn parse_const_decl(&mut self) -> Result<ConstDecl, ParseError> {
        self.expect_kw(Keyword::Const)?;
        let (name, _) = self.expect_ident()?;
        self.expect(&TokenKind::Colon, "`:`")?;
        let ty = self.parse_type()?;
        self.expect(&TokenKind::Eq, "`=`")?;
        let value = self.parse_expr(true)?;
        Ok(ConstDecl { name, ty, value })
    }

    fn parse_type(&mut self) -> Result<TypeExpr, ParseError> {
        let start = self.peek().span;
        if self.eat(&TokenKind::LBracket) {
            let elem = self.parse_type()?;
            self.expect(&TokenKind::Semi, "`;`")?;
            let len = self.parse_expr(true)?;
            let end = self.expect(&TokenKind::RBracket, "`]`")?.span;
            return Ok(TypeExpr {
                kind: TypeKind::Array {
                    elem: Box::new(elem),
                    len: Box::new(len),
                },
                span: start.merge(end),
            });
        }
        if self.eat(&TokenKind::LParen) {
            let mut elems = Vec::new();
            while !self.at(&TokenKind::RParen) && !self.at(&TokenKind::Eof) {
                elems.push(self.parse_type()?);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
            let end = self.expect(&TokenKind::RParen, "`)`")?.span;
            return Ok(TypeExpr {
                kind: TypeKind::Tuple(elems),
                span: start.merge(end),
            });
        }
        if self.eat_kw(Keyword::Dyn) {
            let path = self.parse_path()?;
            let span = start.merge(path.span);
            return Ok(TypeExpr {
                kind: TypeKind::Dyn(path),
                span,
            });
        }
        if self.eat_kw(Keyword::Fn) {
            self.expect(&TokenKind::LParen, "`(`")?;
            let mut params = Vec::new();
            let mut modes = Vec::new();
            while !self.at(&TokenKind::RParen) && !self.at(&TokenKind::Eof) {
                modes.push(self.callback_mode());
                params.push(self.parse_type()?);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
            let mut end = self.expect(&TokenKind::RParen, "`)`")?.span;
            let ret = if self.eat(&TokenKind::Arrow) {
                let t = self.parse_type()?;
                end = t.span;
                Some(Box::new(t))
            } else {
                None
            };
            let effects = if self.at(&TokenKind::Bang) {
                let effs = self.parse_effects()?;
                if let Some(last) = effs.last() {
                    end = last.span;
                }
                effs
            } else {
                Vec::new()
            };
            return Ok(TypeExpr {
                kind: TypeKind::Fn {
                    params,
                    modes,
                    ret,
                    effects,
                },
                span: start.merge(end),
            });
        }

        let path = self.parse_path()?;
        let (args, mut end) = self.parse_type_args(path.span)?;
        let member =
            if self.at(&TokenKind::Dot) && matches!(self.peek_nth(1).kind, TokenKind::Ident(_)) {
                self.bump();
                let (m, msp) = self.expect_ident()?;
                end = msp;
                Some(m)
            } else {
                None
            };
        let region = if self.at(&TokenKind::At) && !self.peek().newline_before {
            self.bump();
            let (r, rsp) = self.expect_ident()?;
            end = rsp;
            Some(r)
        } else {
            None
        };
        Ok(TypeExpr {
            kind: TypeKind::Named {
                path,
                args,
                member,
                region,
            },
            span: start.merge(end),
        })
    }

    /// Only `mut` needs a marker: a callback otherwise reads its argument.
    fn callback_mode(&mut self) -> ParamMode {
        if self.eat_kw(Keyword::Mut) {
            ParamMode::Mut
        } else {
            ParamMode::In
        }
    }

    fn parse_type_args(&mut self, start: Span) -> Result<(Vec<TypeArg>, Span), ParseError> {
        let mut args = Vec::new();
        if !self.eat(&TokenKind::LBracket) {
            return Ok((args, start));
        }
        while !self.at(&TokenKind::RBracket) && !self.at(&TokenKind::Eof) {
            if self.eat(&TokenKind::Bang) {
                let (name, span) = self.expect_ident()?;
                args.push(TypeArg::Effect(EffectSpec {
                    name,
                    arg: None,
                    span,
                }));
            } else {
                args.push(TypeArg::Type(self.parse_type()?));
            }
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        Ok((args, self.expect(&TokenKind::RBracket, "`]`")?.span))
    }

    fn parse_block(&mut self) -> Result<Block, ParseError> {
        let start = self.expect(&TokenKind::LBrace, "`{`")?.span;
        let mut stmts = Vec::new();

        while !self.at(&TokenKind::RBrace) && !self.at(&TokenKind::Eof) {
            let comments = self.take_comments();
            let st_start = self.peek().span;
            if self.at_kw(Keyword::Let) {
                self.bump();
                let is_mut = self.eat_kw(Keyword::Mut);
                let pattern = self.parse_pattern()?;
                let ty = if self.eat(&TokenKind::Colon) {
                    Some(self.parse_type()?)
                } else {
                    None
                };
                self.expect(&TokenKind::Eq, "`=`")?;
                let value = self.parse_expr(true)?;
                let span = st_start.merge(value.span);
                self.eat(&TokenKind::Semi);
                stmts.push(Stmt {
                    comments,
                    kind: StmtKind::Let {
                        is_mut,
                        pattern,
                        ty,
                        value,
                    },
                    span,
                });
            } else if self.at_kw(Keyword::Pool) {
                self.bump();
                let (name, _) = self.expect_ident()?;
                self.expect(&TokenKind::Eq, "`=`")?;
                let value = self.parse_expr(true)?;
                let span = st_start.merge(value.span);
                self.eat(&TokenKind::Semi);
                stmts.push(Stmt {
                    comments,
                    kind: StmtKind::Pool { name, value },
                    span,
                });
            } else {
                let expr = self.parse_expr(true)?;
                if let Some(op) = self.peek_assign_op() {
                    self.bump();
                    let value = self.parse_expr(true)?;
                    let span = expr.span.merge(value.span);
                    self.eat(&TokenKind::Semi);
                    stmts.push(Stmt {
                        comments,
                        kind: StmtKind::Assign {
                            target: expr,
                            op,
                            value,
                        },
                        span,
                    });
                } else {
                    let had_semi = self.eat(&TokenKind::Semi);
                    if !had_semi && self.at(&TokenKind::RBrace) && comments.is_empty() {
                        let end = self.expect(&TokenKind::RBrace, "`}`")?.span;
                        return Ok(Block {
                            stmts,
                            tail: Some(Box::new(expr)),
                            span: start.merge(end),
                        });
                    }
                    if !had_semi && self.at(&TokenKind::RBrace) {
                        // Preserve trailing expression even if preceded by comment
                        let end = self.expect(&TokenKind::RBrace, "`}`")?.span;
                        return Ok(Block {
                            stmts,
                            tail: Some(Box::new(expr)),
                            span: start.merge(end),
                        });
                    }
                    let span = expr.span;
                    stmts.push(Stmt {
                        comments,
                        kind: StmtKind::Expr(expr),
                        span,
                    });
                }
            }
        }
        let end = self.expect(&TokenKind::RBrace, "`}`")?.span;
        Ok(Block {
            stmts,
            tail: None,
            span: start.merge(end),
        })
    }

    fn peek_assign_op(&self) -> Option<AssignOp> {
        if self.peek().newline_before {
            return None;
        }
        match self.peek().kind {
            TokenKind::Eq => Some(AssignOp::Eq),
            TokenKind::PlusEq => Some(AssignOp::PlusEq),
            TokenKind::MinusEq => Some(AssignOp::MinusEq),
            TokenKind::StarEq => Some(AssignOp::StarEq),
            TokenKind::SlashEq => Some(AssignOp::SlashEq),
            _ => None,
        }
    }

    fn parse_pattern(&mut self) -> Result<Pattern, ParseError> {
        let start = self.peek().span;
        if self.eat_kw(Keyword::Mut) {
            let (name, end) = self.expect_ident()?;
            return Ok(Pattern::MutIdent(name, start.merge(end)));
        }
        if self.eat_kw(Keyword::True) {
            return Ok(Pattern::BoolLit(true, start));
        }
        if self.eat_kw(Keyword::False) {
            return Ok(Pattern::BoolLit(false, start));
        }
        if self.eat(&TokenKind::Minus) {
            if let TokenKind::IntLit(v) = self.peek().kind.clone() {
                let end = self.bump().span;
                return Ok(Pattern::IntLit(format!("-{v}"), start.merge(end)));
            }
            return Err(ParseError {
                code: "E0109",
                message: "expected integer literal after `-` in pattern".to_string(),
                span: self.peek().span,
            });
        }
        if let TokenKind::IntLit(v) = self.peek().kind.clone() {
            let end = self.bump().span;
            return Ok(Pattern::IntLit(v, start.merge(end)));
        }
        if self.eat(&TokenKind::LParen) {
            let mut pats = Vec::new();
            while !self.at(&TokenKind::RParen) && !self.at(&TokenKind::Eof) {
                pats.push(self.parse_pattern()?);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
            let end = self.expect(&TokenKind::RParen, "`)`")?.span;
            return Ok(Pattern::Tuple(pats, start.merge(end)));
        }
        let path = self.parse_path()?;
        if path.segments.len() == 1 && path.segments[0].name == "_" {
            return Ok(Pattern::Wildcard(path.span));
        }
        if self.eat(&TokenKind::LParen) {
            let mut args = Vec::new();
            while !self.at(&TokenKind::RParen) && !self.at(&TokenKind::Eof) {
                args.push(self.parse_pattern()?);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
            let end = self.expect(&TokenKind::RParen, "`)`")?.span;
            return Ok(Pattern::Variant {
                span: start.merge(end),
                path,
                args,
            });
        }
        if path.segments.len() == 1 {
            let name = path.segments[0].name.clone();
            if name
                .chars()
                .next()
                .map(|c| c.is_ascii_uppercase())
                .unwrap_or(false)
            {
                return Ok(Pattern::Variant {
                    span: path.span,
                    path,
                    args: Vec::new(),
                });
            }
            return Ok(Pattern::Ident(name, path.span));
        }
        Ok(Pattern::Variant {
            span: path.span,
            path,
            args: Vec::new(),
        })
    }

    fn parse_expr(&mut self, allow_struct_lit: bool) -> Result<Expr, ParseError> {
        self.parse_bp(0, allow_struct_lit)
    }

    fn parse_bp(&mut self, min_bp: u8, allow_struct_lit: bool) -> Result<Expr, ParseError> {
        let mut lhs = self.parse_prefix(allow_struct_lit)?;

        loop {
            // Stop at statement boundaries on newline unless next token continues an expression
            if self.peek().newline_before && !self.is_newline_continuation_token() {
                break;
            }

            // `as Type` cast
            if self.at_kw(Keyword::As) {
                let l_bp = CAST_LEFT_BP;
                if l_bp < min_bp {
                    break;
                }
                self.bump();
                let ty = self.parse_type()?;
                let span = lhs.span.merge(ty.span);
                lhs = Expr {
                    kind: ExprKind::Cast {
                        expr: Box::new(lhs),
                        ty,
                    },
                    span,
                };
                continue;
            }

            let Some((op, l_bp, r_bp)) = self.peek_bin_op() else {
                break;
            };
            if l_bp < min_bp {
                break;
            }
            self.bump();
            let rhs = self.parse_bp(r_bp, allow_struct_lit)?;
            let span = lhs.span.merge(rhs.span);
            lhs = Expr {
                kind: ExprKind::Binary {
                    op,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                },
                span,
            };
        }

        Ok(lhs)
    }

    // `-` is deliberately absent: a line starting with `-` begins a new
    // expression (unary negation), never a subtraction continuing the line above.
    fn is_newline_continuation_token(&self) -> bool {
        matches!(
            self.peek().kind,
            TokenKind::Dot
                | TokenKind::AndAnd
                | TokenKind::OrOr
                | TokenKind::Plus
                | TokenKind::Star
                | TokenKind::Slash
                | TokenKind::EqEq
                | TokenKind::BangEq
                | TokenKind::Lt
                | TokenKind::Le
                | TokenKind::Gt
                | TokenKind::Ge
        )
    }

    fn peek_bin_op(&self) -> Option<(BinOp, u8, u8)> {
        let op = match self.peek().kind {
            TokenKind::OrOr => BinOp::Or,
            TokenKind::AndAnd => BinOp::And,
            TokenKind::EqEq => BinOp::Eq,
            TokenKind::BangEq => BinOp::Ne,
            TokenKind::Lt => BinOp::Lt,
            TokenKind::Le => BinOp::Le,
            TokenKind::Gt => BinOp::Gt,
            TokenKind::Ge => BinOp::Ge,
            TokenKind::DotDot => BinOp::Range,
            TokenKind::Pipe => BinOp::BitOr,
            TokenKind::Caret => BinOp::BitXor,
            TokenKind::Amp => BinOp::BitAnd,
            TokenKind::Plus => BinOp::Add,
            TokenKind::Minus => BinOp::Sub,
            TokenKind::PlusWrap => BinOp::AddWrap,
            TokenKind::MinusWrap => BinOp::SubWrap,
            TokenKind::PlusSat => BinOp::AddSat,
            TokenKind::MinusSat => BinOp::SubSat,
            TokenKind::PlusChk => BinOp::AddChk,
            TokenKind::MinusChk => BinOp::SubChk,
            TokenKind::Star => BinOp::Mul,
            TokenKind::Slash => BinOp::Div,
            TokenKind::Percent => BinOp::Rem,
            TokenKind::StarWrap => BinOp::MulWrap,
            TokenKind::StarSat => BinOp::MulSat,
            TokenKind::StarChk => BinOp::MulChk,
            TokenKind::Shl => BinOp::Shl,
            TokenKind::Shr => BinOp::Shr,
            _ => return None,
        };
        let (l, r) = bin_op_binding_power(op);
        Some((op, l, r))
    }

    fn parse_prefix(&mut self, allow_struct_lit: bool) -> Result<Expr, ParseError> {
        let start = self.peek().span;
        if self.at(&TokenKind::Minus) {
            self.bump();
            let expr = self.parse_bp(PREFIX_RIGHT_BP, allow_struct_lit)?;
            let span = start.merge(expr.span);
            return Ok(Expr {
                kind: ExprKind::Unary {
                    op: UnaryOp::Neg,
                    expr: Box::new(expr),
                },
                span,
            });
        }
        if self.at(&TokenKind::Bang) {
            self.bump();
            let expr = self.parse_bp(PREFIX_RIGHT_BP, allow_struct_lit)?;
            let span = start.merge(expr.span);
            return Ok(Expr {
                kind: ExprKind::Unary {
                    op: UnaryOp::Not,
                    expr: Box::new(expr),
                },
                span,
            });
        }
        if self.at(&TokenKind::Tilde) {
            self.bump();
            let expr = self.parse_bp(PREFIX_RIGHT_BP, allow_struct_lit)?;
            let span = start.merge(expr.span);
            return Ok(Expr {
                kind: ExprKind::Unary {
                    op: UnaryOp::BitNot,
                    expr: Box::new(expr),
                },
                span,
            });
        }
        let primary = self.parse_primary(allow_struct_lit)?;
        self.parse_postfix(primary, allow_struct_lit)
    }

    fn parse_primary(&mut self, allow_struct_lit: bool) -> Result<Expr, ParseError> {
        let start = self.peek().span;
        match self.peek().kind.clone() {
            TokenKind::IntLit(v) => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::IntLit(v),
                    span: start,
                })
            }
            TokenKind::FloatLit(v) => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::FloatLit(v),
                    span: start,
                })
            }
            TokenKind::StringLit(v) => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::StringLit(v),
                    span: start,
                })
            }
            TokenKind::Kw(Keyword::True) => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::BoolLit(true),
                    span: start,
                })
            }
            TokenKind::Kw(Keyword::False) => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::BoolLit(false),
                    span: start,
                })
            }
            TokenKind::Kw(Keyword::SelfKw) => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::SelfRef,
                    span: start,
                })
            }
            TokenKind::Kw(Keyword::Break) => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::Break,
                    span: start,
                })
            }
            TokenKind::Kw(Keyword::Continue) => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::Continue,
                    span: start,
                })
            }
            TokenKind::Kw(Keyword::Return) => {
                self.bump();
                if self.peek().newline_before
                    || self.at(&TokenKind::RBrace)
                    || self.at(&TokenKind::Semi)
                    || self.at(&TokenKind::Comma)
                    || self.at(&TokenKind::Eof)
                {
                    Ok(Expr {
                        kind: ExprKind::Return(None),
                        span: start,
                    })
                } else {
                    let val = self.parse_expr(true)?;
                    let span = start.merge(val.span);
                    Ok(Expr {
                        kind: ExprKind::Return(Some(Box::new(val))),
                        span,
                    })
                }
            }
            TokenKind::Kw(Keyword::Old) => {
                self.bump();
                self.expect(&TokenKind::LParen, "`(`")?;
                let inner = self.parse_expr(true)?;
                let end = self.expect(&TokenKind::RParen, "`)`")?.span;
                Ok(Expr {
                    kind: ExprKind::Old(Box::new(inner)),
                    span: start.merge(end),
                })
            }
            TokenKind::Kw(Keyword::Forall) | TokenKind::Kw(Keyword::Exists) => {
                let kind = if self.at_kw(Keyword::Forall) {
                    QuantKind::Forall
                } else {
                    QuantKind::Exists
                };
                self.bump();
                let (var, _) = self.expect_ident()?;
                self.expect_kw(Keyword::In)?;
                let domain = self.parse_bp(7, false)?;
                self.expect(&TokenKind::FatArrow, "`=>`")?;
                let body = self.parse_expr(allow_struct_lit)?;
                let span = start.merge(body.span);
                Ok(Expr {
                    kind: ExprKind::Quant {
                        kind,
                        var,
                        domain: Box::new(domain),
                        body: Box::new(body),
                    },
                    span,
                })
            }
            TokenKind::Kw(Keyword::If) => self.parse_if_expr(),
            TokenKind::Kw(Keyword::Match) => self.parse_match_expr(),
            TokenKind::Kw(Keyword::For) => self.parse_for_expr(),
            TokenKind::Kw(Keyword::While) => self.parse_while_expr(),
            TokenKind::Kw(Keyword::Async) => self.parse_async_scope_expr(),
            TokenKind::Pipe | TokenKind::OrOr => {
                let empty = self.bump().kind == TokenKind::OrOr;
                let mut params = Vec::new();
                let mut modes = Vec::new();
                if !empty {
                    while !self.at(&TokenKind::Pipe) && !self.at(&TokenKind::Eof) {
                        modes.push(self.callback_mode());
                        params.push(self.expect_ident()?.0);
                        if !self.eat(&TokenKind::Comma) {
                            break;
                        }
                    }
                    self.expect(&TokenKind::Pipe, "`|`")?;
                }
                let body = self.parse_expr(true)?;
                let span = start.merge(body.span);
                Ok(Expr {
                    kind: ExprKind::Closure {
                        params,
                        modes,
                        body: Box::new(body),
                    },
                    span,
                })
            }
            TokenKind::LBrace => {
                let blk = self.parse_block()?;
                let span = blk.span;
                Ok(Expr {
                    kind: ExprKind::Block(blk),
                    span,
                })
            }
            TokenKind::LParen => {
                self.bump();
                if self.at(&TokenKind::RParen) {
                    let end = self.bump().span;
                    return Ok(Expr {
                        kind: ExprKind::Tuple(Vec::new()),
                        span: start.merge(end),
                    });
                }
                let first = self.parse_expr(true)?;
                if self.eat(&TokenKind::Comma) {
                    let mut elems = vec![first];
                    while !self.at(&TokenKind::RParen) && !self.at(&TokenKind::Eof) {
                        elems.push(self.parse_expr(true)?);
                        if !self.eat(&TokenKind::Comma) {
                            break;
                        }
                    }
                    let end = self.expect(&TokenKind::RParen, "`)`")?.span;
                    Ok(Expr {
                        kind: ExprKind::Tuple(elems),
                        span: start.merge(end),
                    })
                } else {
                    let end = self.expect(&TokenKind::RParen, "`)`")?.span;
                    Ok(Expr {
                        kind: ExprKind::Grouped(Box::new(first)),
                        span: start.merge(end),
                    })
                }
            }
            TokenKind::LBracket => {
                self.bump();
                let mut elems = Vec::new();
                while !self.at(&TokenKind::RBracket) && !self.at(&TokenKind::Eof) {
                    elems.push(self.parse_expr(true)?);
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
                let end = self.expect(&TokenKind::RBracket, "`]`")?.span;
                Ok(Expr {
                    kind: ExprKind::ArrayLit(elems),
                    span: start.merge(end),
                })
            }
            TokenKind::Ident(name) => {
                self.bump();
                // Check for `::` path (e.g. `SlotPool::try_reserve`, `usize::MAX`)
                if self.at(&TokenKind::ColonColon) {
                    let mut segments = vec![PathSegment {
                        name,
                        sep: PathSep::None,
                    }];
                    let mut span = start;
                    while self.eat(&TokenKind::ColonColon) {
                        let (seg, seg_sp) = self.function_name()?;
                        span = span.merge(seg_sp);
                        segments.push(PathSegment {
                            name: seg,
                            sep: PathSep::ColonColon,
                        });
                    }
                    let path = Path { segments, span };
                    if allow_struct_lit && self.at(&TokenKind::LBrace) {
                        return self.parse_struct_lit(path);
                    }
                    Ok(Expr {
                        kind: ExprKind::Path(path),
                        span,
                    })
                } else if allow_struct_lit
                    && self.at(&TokenKind::LBrace)
                    && name
                        .chars()
                        .next()
                        .map(|c| c.is_ascii_uppercase())
                        .unwrap_or(false)
                {
                    let path = Path {
                        segments: vec![PathSegment {
                            name,
                            sep: PathSep::None,
                        }],
                        span: start,
                    };
                    self.parse_struct_lit(path)
                } else {
                    Ok(Expr {
                        kind: ExprKind::Ident(name),
                        span: start,
                    })
                }
            }
            other => Err(ParseError {
                code: "E0108",
                message: format!("expected expression, found {other:?}"),
                span: start,
            }),
        }
    }

    fn parse_struct_lit(&mut self, path: Path) -> Result<Expr, ParseError> {
        let start = path.span;
        self.expect(&TokenKind::LBrace, "`{`")?;
        let mut fields = Vec::new();
        while !self.at(&TokenKind::RBrace) && !self.at(&TokenKind::Eof) {
            let (fname, fstart) = self.expect_ident()?;
            self.expect(&TokenKind::Colon, "`:`")?;
            let value = self.parse_expr(true)?;
            let fspan = fstart.merge(value.span);
            fields.push(StructLitField {
                name: fname,
                value,
                span: fspan,
            });
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        let end = self.expect(&TokenKind::RBrace, "`}`")?.span;
        Ok(Expr {
            kind: ExprKind::StructLit { path, fields },
            span: start.merge(end),
        })
    }

    fn parse_postfix(
        &mut self,
        mut expr: Expr,
        _allow_struct_lit: bool,
    ) -> Result<Expr, ParseError> {
        loop {
            if self.peek().newline_before && !self.at(&TokenKind::Dot) {
                break;
            }
            if self.at(&TokenKind::Dot) {
                self.bump();
                if self.eat_kw(Keyword::Await) {
                    let end = self.previous_span;
                    let span = expr.span.merge(end);
                    expr = Expr {
                        kind: ExprKind::Await(Box::new(expr)),
                        span,
                    };
                } else {
                    let (name, end) = self.expect_ident()?;
                    let span = expr.span.merge(end);
                    expr = Expr {
                        kind: ExprKind::Field {
                            target: Box::new(expr),
                            name,
                        },
                        span,
                    };
                }
            } else if self.at(&TokenKind::Question) {
                let end = self.bump().span;
                let span = expr.span.merge(end);
                expr = Expr {
                    kind: ExprKind::Try(Box::new(expr)),
                    span,
                };
            } else if self.at(&TokenKind::LParen) {
                self.bump();
                let mut args = Vec::new();
                while !self.at(&TokenKind::RParen) && !self.at(&TokenKind::Eof) {
                    let a_start = self.peek().span;
                    let mode = if self.eat_kw(Keyword::Mut) {
                        ParamMode::Mut
                    } else if self.eat_kw(Keyword::Move) {
                        ParamMode::Move
                    } else {
                        ParamMode::In
                    };
                    let a_expr = self.parse_expr(true)?;
                    let a_span = a_start.merge(a_expr.span);
                    args.push(CallArg {
                        mode,
                        expr: a_expr,
                        span: a_span,
                    });
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
                let end = self.expect(&TokenKind::RParen, "`)`")?.span;
                let span = expr.span.merge(end);
                expr = Expr {
                    kind: ExprKind::Call {
                        callee: Box::new(expr),
                        args,
                    },
                    span,
                };
            } else if self.at(&TokenKind::LBracket) {
                let specialization = self.brackets_before_call();
                self.bump();
                let mut items = Vec::new();
                while !self.at(&TokenKind::RBracket) && !self.at(&TokenKind::Eof) {
                    if self.eat(&TokenKind::Bang) {
                        let (ename, esp) = self.expect_ident()?;
                        items.push(BracketItem::Effect(EffectSpec {
                            name: ename,
                            arg: None,
                            span: esp,
                        }));
                    } else if self.looks_like_strict_type_arg()
                        || (specialization
                            && matches!(self.peek().kind, TokenKind::Ident(_))
                            && matches!(
                                self.peek_nth(1).kind,
                                TokenKind::LBracket
                                    | TokenKind::ColonColon
                                    | TokenKind::Comma
                                    | TokenKind::RBracket
                            ))
                        // A tuple cannot index anything, so before a call it is a type.
                        || (specialization && self.at_tuple())
                    {
                        items.push(BracketItem::Type(self.parse_type()?));
                    } else {
                        items.push(BracketItem::Expr(self.parse_expr(true)?));
                    }
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
                let end = self.expect(&TokenKind::RBracket, "`]`")?.span;
                let span = expr.span.merge(end);
                expr = Expr {
                    kind: ExprKind::Bracket {
                        target: Box::new(expr),
                        items,
                    },
                    span,
                };
            } else {
                break;
            }
        }
        Ok(expr)
    }

    // A composite type argument in f[Result[T, E]](...) has the same token
    // prefix as an indexed expression. Only a following call specializes it.
    fn brackets_before_call(&mut self) -> bool {
        let mut depth = 0;
        let mut i = 0;
        loop {
            match self.peek_nth(i).kind {
                TokenKind::Eof => return false,
                TokenKind::LBracket => depth += 1,
                TokenKind::RBracket => {
                    depth -= 1;
                    if depth == 0 {
                        return self.peek_nth(i + 1).kind == TokenKind::LParen;
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }

    /// Whether the next tokens are a parenthesized list with a top-level comma.
    fn at_tuple(&mut self) -> bool {
        if !self.at(&TokenKind::LParen) {
            return false;
        }
        let mut depth = 0;
        for i in 0.. {
            match self.peek_nth(i).kind {
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => depth -= 1,
                TokenKind::Comma if depth == 1 => return true,
                TokenKind::Eof => return false,
                _ => {}
            }
            if depth == 0 {
                return false;
            }
        }
        false
    }

    fn looks_like_strict_type_arg(&self) -> bool {
        match &self.peek().kind {
            TokenKind::Kw(Keyword::Dyn) | TokenKind::Kw(Keyword::Fn) => true,
            TokenKind::Ident(s) => is_primitive_type(s),
            _ => false,
        }
    }

    fn parse_if_expr(&mut self) -> Result<Expr, ParseError> {
        let start = self.expect_kw(Keyword::If)?.span;
        let cond = self.parse_expr(false)?;
        let then_branch = self.parse_block()?;
        let mut end = then_branch.span;
        let else_branch = if self.eat_kw(Keyword::Else) {
            let e = if self.at_kw(Keyword::If) {
                self.parse_if_expr()?
            } else {
                let blk = self.parse_block()?;
                let sp = blk.span;
                Expr {
                    kind: ExprKind::Block(blk),
                    span: sp,
                }
            };
            end = e.span;
            Some(Box::new(e))
        } else {
            None
        };
        Ok(Expr {
            kind: ExprKind::If {
                cond: Box::new(cond),
                then_branch,
                else_branch,
            },
            span: start.merge(end),
        })
    }

    fn parse_match_expr(&mut self) -> Result<Expr, ParseError> {
        let start = self.expect_kw(Keyword::Match)?.span;
        let scrutinee = self.parse_expr(false)?;
        self.expect(&TokenKind::LBrace, "`{`")?;
        let mut arms = Vec::new();
        while !self.at(&TokenKind::RBrace) && !self.at(&TokenKind::Eof) {
            let a_start = self.peek().span;
            let pattern = self.parse_pattern()?;
            self.expect(&TokenKind::FatArrow, "`=>`")?;
            let body = self.parse_expr(true)?;
            let a_span = a_start.merge(body.span);
            arms.push(MatchArm {
                pattern,
                body,
                span: a_span,
            });
            self.eat(&TokenKind::Comma);
        }
        let end = self.expect(&TokenKind::RBrace, "`}`")?.span;
        Ok(Expr {
            kind: ExprKind::Match {
                scrutinee: Box::new(scrutinee),
                arms,
            },
            span: start.merge(end),
        })
    }

    fn parse_for_expr(&mut self) -> Result<Expr, ParseError> {
        let start = self.expect_kw(Keyword::For)?.span;
        let (var, _) = self.expect_ident()?;
        self.expect_kw(Keyword::In)?;
        let iter = self.parse_expr(false)?;
        let contracts = self.parse_contracts()?;
        let body = self.parse_block()?;
        let span = start.merge(body.span);
        Ok(Expr {
            kind: ExprKind::For {
                var,
                iter: Box::new(iter),
                contracts,
                body,
            },
            span,
        })
    }

    fn parse_while_expr(&mut self) -> Result<Expr, ParseError> {
        let start = self.expect_kw(Keyword::While)?.span;
        let cond = self.parse_expr(false)?;
        let contracts = self.parse_contracts()?;
        let body = self.parse_block()?;
        let span = start.merge(body.span);
        Ok(Expr {
            kind: ExprKind::While {
                cond: Box::new(cond),
                contracts,
                body,
            },
            span,
        })
    }

    fn parse_async_scope_expr(&mut self) -> Result<Expr, ParseError> {
        let start = self.expect_kw(Keyword::Async)?.span;
        self.expect_kw(Keyword::Scope)?;
        self.expect(&TokenKind::LParen, "`(`")?;
        let arg_start = self.peek().span;
        let mode = if self.eat_kw(Keyword::Mut) {
            ParamMode::Mut
        } else if self.eat_kw(Keyword::Move) {
            ParamMode::Move
        } else {
            ParamMode::In
        };
        let pool_inner = self.parse_expr(true)?;
        let pool_expr = CallArg {
            mode,
            span: arg_start.merge(pool_inner.span),
            expr: pool_inner,
        };
        self.expect(&TokenKind::RParen, "`)`")?;
        self.expect(&TokenKind::Pipe, "`|`")?;
        let (scope_var, _) = self.expect_ident()?;
        self.expect(&TokenKind::Pipe, "`|`")?;
        let body = self.parse_block()?;
        let span = start.merge(body.span);
        Ok(Expr {
            kind: ExprKind::AsyncScope {
                pool_expr: Box::new(pool_expr),
                scope_var,
                body,
            },
            span,
        })
    }
}

pub fn is_primitive_type(s: &str) -> bool {
    matches!(
        s,
        "bool"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "usize"
            | "f32"
            | "f64"
            | "char"
            | "int"
            | "real"
            | "unit"
    )
}

/// Pratt left binding power of `as` type casts.
pub const CAST_LEFT_BP: u8 = 19;

/// Pratt right binding power of prefix unary operators (`-`, `!`, `~`).
pub const PREFIX_RIGHT_BP: u8 = 21;

/// Authoritative Pratt `(left_bp, right_bp)` binding powers for binary operators.
pub const fn bin_op_binding_power(op: BinOp) -> (u8, u8) {
    match op {
        BinOp::Or => (1, 2),
        BinOp::And => (3, 4),
        BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => (5, 6),
        BinOp::Range => (7, 8),
        BinOp::BitOr => (9, 10),
        BinOp::BitXor => (11, 12),
        BinOp::BitAnd => (13, 14),
        BinOp::Add
        | BinOp::Sub
        | BinOp::AddWrap
        | BinOp::SubWrap
        | BinOp::AddSat
        | BinOp::SubSat
        | BinOp::AddChk
        | BinOp::SubChk => (15, 16),
        BinOp::Mul
        | BinOp::Div
        | BinOp::Rem
        | BinOp::MulWrap
        | BinOp::MulSat
        | BinOp::MulChk
        | BinOp::Shl
        | BinOp::Shr => (17, 18),
    }
}

#[cfg(test)]
#[path = "parser_properties.rs"]
mod properties;
