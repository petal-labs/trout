//! Trout v0.1 Lexer — exact 40 reserved keywords and newline-aware tokens.

use crate::span::Span;

/// Exact 40 reserved keywords specified in Trout Language Specification v0.1 §2.1.
pub const ALL_KEYWORDS: [&str; 40] = [
    // Declarations (10)
    "spec", "impl", "fn", "ghost", "struct", "enum", "type", "const", "pub", "use",
    // Bindings & Ownership (5)
    "let", "mut", "move", "pool", "self", // Control Flow & Async (12)
    "if", "else", "match", "for", "while", "in", "return", "break", "continue", "async", "await",
    "scope", // Contracts & Verification (7)
    "req", "ens", "inv", "dec", "old", "forall", "exists",
    // Interop, Dispatch & Literals (6)
    "trusted", "extern", "dyn", "as", "true", "false",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Keyword {
    Spec,
    Impl,
    Fn,
    Ghost,
    Struct,
    Enum,
    Type,
    Const,
    Pub,
    Use,
    Let,
    Mut,
    Move,
    Pool,
    SelfKw,
    If,
    Else,
    Match,
    For,
    While,
    In,
    Return,
    Break,
    Continue,
    Async,
    Await,
    Scope,
    Req,
    Ens,
    Inv,
    Dec,
    Old,
    Forall,
    Exists,
    Trusted,
    Extern,
    Dyn,
    As,
    True,
    False,
}

impl Keyword {
    pub fn from_ident(s: &str) -> Option<Self> {
        Some(match s {
            "spec" => Self::Spec,
            "impl" => Self::Impl,
            "fn" => Self::Fn,
            "ghost" => Self::Ghost,
            "struct" => Self::Struct,
            "enum" => Self::Enum,
            "type" => Self::Type,
            "const" => Self::Const,
            "pub" => Self::Pub,
            "use" => Self::Use,
            "let" => Self::Let,
            "mut" => Self::Mut,
            "move" => Self::Move,
            "pool" => Self::Pool,
            "self" => Self::SelfKw,
            "if" => Self::If,
            "else" => Self::Else,
            "match" => Self::Match,
            "for" => Self::For,
            "while" => Self::While,
            "in" => Self::In,
            "return" => Self::Return,
            "break" => Self::Break,
            "continue" => Self::Continue,
            "async" => Self::Async,
            "await" => Self::Await,
            "scope" => Self::Scope,
            "req" => Self::Req,
            "ens" => Self::Ens,
            "inv" => Self::Inv,
            "dec" => Self::Dec,
            "old" => Self::Old,
            "forall" => Self::Forall,
            "exists" => Self::Exists,
            "trusted" => Self::Trusted,
            "extern" => Self::Extern,
            "dyn" => Self::Dyn,
            "as" => Self::As,
            "true" => Self::True,
            "false" => Self::False,
            _ => return None,
        })
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Spec => "spec",
            Self::Impl => "impl",
            Self::Fn => "fn",
            Self::Ghost => "ghost",
            Self::Struct => "struct",
            Self::Enum => "enum",
            Self::Type => "type",
            Self::Const => "const",
            Self::Pub => "pub",
            Self::Use => "use",
            Self::Let => "let",
            Self::Mut => "mut",
            Self::Move => "move",
            Self::Pool => "pool",
            Self::SelfKw => "self",
            Self::If => "if",
            Self::Else => "else",
            Self::Match => "match",
            Self::For => "for",
            Self::While => "while",
            Self::In => "in",
            Self::Return => "return",
            Self::Break => "break",
            Self::Continue => "continue",
            Self::Async => "async",
            Self::Await => "await",
            Self::Scope => "scope",
            Self::Req => "req",
            Self::Ens => "ens",
            Self::Inv => "inv",
            Self::Dec => "dec",
            Self::Old => "old",
            Self::Forall => "forall",
            Self::Exists => "exists",
            Self::Trusted => "trusted",
            Self::Extern => "extern",
            Self::Dyn => "dyn",
            Self::As => "as",
            Self::True => "true",
            Self::False => "false",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenKind {
    Kw(Keyword),
    Ident(String),
    IntLit(String),
    FloatLit(String),
    StringLit(String),
    // Delimiters
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    // Punctuation & Operators
    Comma,
    Dot,
    DotDot,
    Colon,
    ColonColon,
    Semi,
    Arrow,    // ->
    FatArrow, // =>
    At,       // @
    Bang,     // !
    Question, // ?
    Pipe,     // |
    Amp,      // &
    Caret,    // ^
    Tilde,    // ~
    Eq,       // =
    EqEq,     // ==
    BangEq,   // !=
    Lt,       // <
    Le,       // <=
    Gt,       // >
    Ge,       // >=
    AndAnd,   // &&
    OrOr,     // ||
    Plus,     // +
    Minus,    // -
    Star,     // *
    Slash,    // /
    Percent,  // %
    Shl,      // <<
    Shr,      // >>
    // Explicit overflow-mode operators
    PlusWrap,  // +%
    MinusWrap, // -%
    StarWrap,  // *%
    PlusSat,   // +|
    MinusSat,  // -|
    StarSat,   // *|
    PlusChk,   // +?
    MinusChk,  // -?
    StarChk,   // *?
    // Compound assignments
    PlusEq,
    MinusEq,
    StarEq,
    SlashEq,
    Eof,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
    pub newline_before: bool,
    pub leading_comments: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LexError {
    pub code: &'static str,
    pub message: String,
    pub span: Span,
}

/// Decodes the `\u{...}` or `\xNN` escape whose backslash is at `start`. Returns the character
/// and the offset just past the escape. `\x` stops at 7F so that a string stays valid UTF-8.
fn code_point_escape(src: &str, start: usize) -> Result<(char, usize), LexError> {
    let body = start + 2;
    let rest = &src[body..];
    let error = |len: usize, message: &str| LexError {
        code: "E0002",
        message: message.to_string(),
        span: Span::new(start, body + len),
    };
    if src.as_bytes()[start + 1] == b'x' {
        let len = rest
            .bytes()
            .take(2)
            .take_while(u8::is_ascii_hexdigit)
            .count();
        return match u8::from_str_radix(&rest[..len], 16) {
            Ok(n) if len == 2 && n <= 0x7F => Ok((n as char, body + 2)),
            Ok(_) if len == 2 => Err(error(
                2,
                "`\\x` accepts 00 to 7F; use `\\u{...}` for other characters",
            )),
            _ => Err(error(len, "`\\x` needs exactly two hexadecimal digits")),
        };
    }
    let digits = rest
        .strip_prefix('{')
        .map(|r| r.bytes().take_while(u8::is_ascii_hexdigit).count());
    match digits {
        Some(len) if (1..=6).contains(&len) && rest.as_bytes().get(len + 1) == Some(&b'}') => {
            u32::from_str_radix(&rest[1..=len], 16)
                .ok()
                .and_then(char::from_u32)
                .map(|ch| (ch, body + len + 2))
                .ok_or_else(|| {
                    error(
                        len + 2,
                        "`\\u{...}` needs a Unicode scalar value: at most 10FFFF and not a surrogate",
                    )
                })
        }
        Some(len) => Err(error(
            len + 1,
            "`\\u` needs one to six hexadecimal digits in braces, as in `\\u{1b}`",
        )),
        None => Err(error(
            0,
            "`\\u` needs one to six hexadecimal digits in braces, as in `\\u{1b}`",
        )),
    }
}

pub fn lex(src: &str) -> Result<Vec<Token>, LexError> {
    tokens(src).collect()
}

// Emit one EOF token (including trailing trivia), or stop at the first lexical error.
pub(crate) fn tokens(src: &str) -> impl Iterator<Item = Result<Token, LexError>> {
    let mut offset = 0;
    let mut finished = false;
    std::iter::from_fn(move || {
        if finished {
            return None;
        }
        let next = scan(src, &mut offset);
        finished = !matches!(&next, Ok(token) if token.kind != TokenKind::Eof);
        Some(next)
    })
}

fn scan(src: &str, offset: &mut usize) -> Result<Token, LexError> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = *offset;
    let mut newline_before = false;
    let mut pending_comments = Vec::new();

    while i < len {
        let b = bytes[i];
        // Whitespace
        if b == b' ' || b == b'\t' || b == b'\r' {
            i += 1;
            continue;
        }
        if b == b'\n' {
            newline_before = true;
            i += 1;
            continue;
        }
        // Line comment
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            let start = i;
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            let comment = &src[start..i];
            pending_comments.push(comment.strip_suffix('\r').unwrap_or(comment).to_string());
            continue;
        }

        let start = i;
        let kind = match b {
            b'(' => {
                i += 1;
                TokenKind::LParen
            }
            b')' => {
                i += 1;
                TokenKind::RParen
            }
            b'{' => {
                i += 1;
                TokenKind::LBrace
            }
            b'}' => {
                i += 1;
                TokenKind::RBrace
            }
            b'[' => {
                i += 1;
                TokenKind::LBracket
            }
            b']' => {
                i += 1;
                TokenKind::RBracket
            }
            b',' => {
                i += 1;
                TokenKind::Comma
            }
            b';' => {
                i += 1;
                TokenKind::Semi
            }
            b'@' => {
                i += 1;
                TokenKind::At
            }
            b'?' => {
                i += 1;
                TokenKind::Question
            }
            b'.' => {
                if i + 1 < len && bytes[i + 1] == b'.' {
                    i += 2;
                    TokenKind::DotDot
                } else {
                    i += 1;
                    TokenKind::Dot
                }
            }
            b':' => {
                if i + 1 < len && bytes[i + 1] == b':' {
                    i += 2;
                    TokenKind::ColonColon
                } else {
                    i += 1;
                    TokenKind::Colon
                }
            }
            b'=' => {
                if i + 1 < len && bytes[i + 1] == b'=' {
                    i += 2;
                    TokenKind::EqEq
                } else if i + 1 < len && bytes[i + 1] == b'>' {
                    i += 2;
                    TokenKind::FatArrow
                } else {
                    i += 1;
                    TokenKind::Eq
                }
            }
            b'!' => {
                if i + 1 < len && bytes[i + 1] == b'=' {
                    i += 2;
                    TokenKind::BangEq
                } else {
                    i += 1;
                    TokenKind::Bang
                }
            }
            b'<' => {
                if i + 1 < len && bytes[i + 1] == b'=' {
                    i += 2;
                    TokenKind::Le
                } else if i + 1 < len && bytes[i + 1] == b'<' {
                    i += 2;
                    TokenKind::Shl
                } else {
                    i += 1;
                    TokenKind::Lt
                }
            }
            b'>' => {
                if i + 1 < len && bytes[i + 1] == b'=' {
                    i += 2;
                    TokenKind::Ge
                } else if i + 1 < len && bytes[i + 1] == b'>' {
                    i += 2;
                    TokenKind::Shr
                } else {
                    i += 1;
                    TokenKind::Gt
                }
            }
            b'&' => {
                if i + 1 < len && bytes[i + 1] == b'&' {
                    i += 2;
                    TokenKind::AndAnd
                } else {
                    i += 1;
                    TokenKind::Amp
                }
            }
            b'|' => {
                if i + 1 < len && bytes[i + 1] == b'|' {
                    i += 2;
                    TokenKind::OrOr
                } else {
                    i += 1;
                    TokenKind::Pipe
                }
            }
            b'+' => {
                if i + 1 < len && bytes[i + 1] == b'%' {
                    i += 2;
                    TokenKind::PlusWrap
                } else if i + 1 < len && bytes[i + 1] == b'|' {
                    i += 2;
                    TokenKind::PlusSat
                } else if i + 1 < len && bytes[i + 1] == b'?' {
                    i += 2;
                    TokenKind::PlusChk
                } else if i + 1 < len && bytes[i + 1] == b'=' {
                    i += 2;
                    TokenKind::PlusEq
                } else {
                    i += 1;
                    TokenKind::Plus
                }
            }
            b'-' => {
                if i + 1 < len && bytes[i + 1] == b'>' {
                    i += 2;
                    TokenKind::Arrow
                } else if i + 1 < len && bytes[i + 1] == b'%' {
                    i += 2;
                    TokenKind::MinusWrap
                } else if i + 1 < len && bytes[i + 1] == b'|' {
                    i += 2;
                    TokenKind::MinusSat
                } else if i + 1 < len && bytes[i + 1] == b'?' {
                    i += 2;
                    TokenKind::MinusChk
                } else if i + 1 < len && bytes[i + 1] == b'=' {
                    i += 2;
                    TokenKind::MinusEq
                } else {
                    i += 1;
                    TokenKind::Minus
                }
            }
            b'*' => {
                if i + 1 < len && bytes[i + 1] == b'%' {
                    i += 2;
                    TokenKind::StarWrap
                } else if i + 1 < len && bytes[i + 1] == b'|' {
                    i += 2;
                    TokenKind::StarSat
                } else if i + 1 < len && bytes[i + 1] == b'?' {
                    i += 2;
                    TokenKind::StarChk
                } else if i + 1 < len && bytes[i + 1] == b'=' {
                    i += 2;
                    TokenKind::StarEq
                } else {
                    i += 1;
                    TokenKind::Star
                }
            }
            b'/' => {
                if i + 1 < len && bytes[i + 1] == b'=' {
                    i += 2;
                    TokenKind::SlashEq
                } else {
                    i += 1;
                    TokenKind::Slash
                }
            }
            b'%' => {
                i += 1;
                TokenKind::Percent
            }
            b'^' => {
                i += 1;
                TokenKind::Caret
            }
            b'~' => {
                i += 1;
                TokenKind::Tilde
            }
            b'"' => {
                i += 1;
                let mut val = String::new();
                let mut closed = false;
                while i < len {
                    let c = bytes[i];
                    if c == b'\\' && i + 1 < len {
                        i += 1;
                        match bytes[i] {
                            b'n' => val.push('\n'),
                            b'r' => val.push('\r'),
                            b't' => val.push('\t'),
                            b'\\' => val.push('\\'),
                            b'"' => val.push('"'),
                            b'u' | b'x' => {
                                let (ch, end) = code_point_escape(src, i - 1)?;
                                val.push(ch);
                                i = end - 1;
                            }
                            _ => {
                                let other = src[i..].chars().next().unwrap_or('\\');
                                return Err(LexError {
                                    code: "E0002",
                                    message: format!("unknown string escape `\\{other}`"),
                                    span: Span::new(i - 1, i + other.len_utf8()),
                                });
                            }
                        }
                        i += 1;
                    } else if c == b'"' {
                        i += 1;
                        closed = true;
                        break;
                    } else if c == b'\n' {
                        break;
                    } else {
                        let ch = src[i..].chars().next().unwrap();
                        val.push(ch);
                        i += ch.len_utf8();
                    }
                }
                if !closed {
                    return Err(LexError {
                        code: "E0001",
                        message: "unterminated string literal".to_string(),
                        span: Span::new(start, i),
                    });
                }
                TokenKind::StringLit(val)
            }
            b'0'..=b'9' => {
                if b == b'0' && i + 1 < len && (bytes[i + 1] == b'x' || bytes[i + 1] == b'X') {
                    i += 2;
                    while i < len && (bytes[i].is_ascii_hexdigit() || bytes[i] == b'_') {
                        i += 1;
                    }
                    TokenKind::IntLit(src[start..i].to_string())
                } else {
                    while i < len && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                        i += 1;
                    }
                    let mut is_float = false;
                    // Only treat '.' as decimal point when followed by an ASCII digit (preserves `0..n` and `100.ms`)
                    if i + 1 < len && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() {
                        is_float = true;
                        i += 1;
                        while i < len && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                            i += 1;
                        }
                    }
                    if i < len && (bytes[i] == b'e' || bytes[i] == b'E') {
                        is_float = true;
                        i += 1;
                        if i < len && (bytes[i] == b'+' || bytes[i] == b'-') {
                            i += 1;
                        }
                        while i < len && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                            i += 1;
                        }
                    }
                    if is_float {
                        TokenKind::FloatLit(src[start..i].to_string())
                    } else {
                        TokenKind::IntLit(src[start..i].to_string())
                    }
                }
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                i += 1;
                while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                let text = &src[start..i];
                if let Some(kw) = Keyword::from_ident(text) {
                    TokenKind::Kw(kw)
                } else {
                    TokenKind::Ident(text.to_string())
                }
            }
            _ => {
                let ch = src[i..].chars().next().unwrap();
                return Err(LexError {
                    code: "E0003",
                    message: format!("unexpected character `{ch}`"),
                    span: Span::new(start, start + ch.len_utf8()),
                });
            }
        };

        *offset = i;
        return Ok(Token {
            kind,
            span: Span::new(start, i),
            newline_before,
            leading_comments: pending_comments,
        });
    }

    Ok(Token {
        kind: TokenKind::Eof,
        span: Span::new(len, len),
        newline_before,
        leading_comments: pending_comments,
    })
}
