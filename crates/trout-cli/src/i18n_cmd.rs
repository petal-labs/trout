//! Opt-in typed message catalog compiler and validator (`trout i18n check` / `trout i18n compile`).
//!
//! Compiles `trout.i18n.catalog.v1` source catalogs into deterministic, immutable
//! `.rodata` lookup tables (`std::i18n::catalog::CompiledCatalog`) and callable typed
//! Trout bindings while rejecting placeholder drift, invalid plural categories,
//! missing `other` branches, duplicate IDs, missing mandatory translations, and
//! fallback cycles with stable `file:line:column` + `message_id` diagnostics.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use trout_core::{JsonVal, sha256_prefixed};
use trout_syntax::{format_source, parse_source};

const CATALOG_MANIFEST_SCHEMA: &str = "trout.i18n.catalog.v1";
const HEX_NONE: u32 = 0x00ff_ffff;
const MAX_HEX_VAL: usize = 0x00ff_fffe;

const TROUT_RESERVED_KEYWORDS: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "dec", "dyn", "else", "ens", "enum",
    "false", "fn", "for", "ghost", "if", "impl", "in", "inv", "let", "match", "move", "mut",
    "pool", "pub", "req", "return", "self", "Self", "spec", "struct", "true", "try", "type", "use",
    "where", "while",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Span {
    line: usize,
    col: usize,
}

#[derive(Debug)]
enum SpannedJson {
    Null(Span),
    Bool(bool, Span),
    Number(Span),
    Str(String, Span),
    Array(Vec<SpannedJson>, Span),
    Object(Vec<(String, Span, SpannedJson)>, Span),
}

impl SpannedJson {
    fn span(&self) -> Span {
        match self {
            SpannedJson::Null(s)
            | SpannedJson::Bool(_, s)
            | SpannedJson::Number(s)
            | SpannedJson::Str(_, s)
            | SpannedJson::Array(_, s)
            | SpannedJson::Object(_, s) => *s,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            SpannedJson::Str(s, _) => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            SpannedJson::Bool(b, _) => Some(*b),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[SpannedJson]> {
        match self {
            SpannedJson::Array(xs, _) => Some(xs.as_slice()),
            _ => None,
        }
    }

    fn as_object(&self) -> Option<&[(String, Span, SpannedJson)]> {
        match self {
            SpannedJson::Object(entries, _) => Some(entries.as_slice()),
            _ => None,
        }
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    line: usize,
    col: usize,
}

impl<'a> JsonParser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            bytes: src.as_bytes(),
            pos: 0,
            line: 1,
            col: 1,
        }
    }

    fn span(&self) -> Span {
        Span {
            line: self.line,
            col: self.col,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let b = self.bytes.get(self.pos).copied()?;
        self.pos += 1;
        if b == b'\n' {
            self.line += 1;
            self.col = 1;
        } else {
            self.col += 1;
        }
        Some(b)
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.bump();
            } else {
                break;
            }
        }
    }

    fn parse_root(mut self) -> Result<SpannedJson, (Span, String)> {
        self.skip_ws();
        let v = self.parse_value()?;
        self.skip_ws();
        if self.pos < self.bytes.len() {
            return Err((
                self.span(),
                "unexpected trailing tokens after JSON value".into(),
            ));
        }
        Ok(v)
    }

    fn parse_value(&mut self) -> Result<SpannedJson, (Span, String)> {
        self.skip_ws();
        let sp = self.span();
        match self.peek() {
            Some(b'{') => self.parse_object(),
            Some(b'[') => self.parse_array(),
            Some(b'"') => self.parse_string().map(|s| SpannedJson::Str(s, sp)),
            Some(b't') => self
                .expect_lit("true")
                .map(|()| SpannedJson::Bool(true, sp)),
            Some(b'f') => self
                .expect_lit("false")
                .map(|()| SpannedJson::Bool(false, sp)),
            Some(b'n') => self.expect_lit("null").map(|()| SpannedJson::Null(sp)),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            Some(other) => Err((
                sp,
                format!("unexpected character `{}` in JSON", other as char),
            )),
            None => Err((sp, "unexpected end of JSON input".into())),
        }
    }

    fn expect_lit(&mut self, lit: &str) -> Result<(), (Span, String)> {
        let sp = self.span();
        for expected in lit.bytes() {
            match self.bump() {
                Some(b) if b == expected => {}
                _ => return Err((sp, format!("expected `{lit}`"))),
            }
        }
        Ok(())
    }

    fn parse_number(&mut self) -> Result<SpannedJson, (Span, String)> {
        let sp = self.span();
        if self.peek() == Some(b'-') {
            self.bump();
        }
        match self.peek() {
            Some(b'0') => {
                self.bump();
            }
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.bump();
                }
            }
            _ => return Err((sp, "invalid JSON number".into())),
        }
        if self.peek() == Some(b'.') {
            self.bump();
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err((self.span(), "invalid fractional JSON number".into()));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.bump();
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.bump();
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.bump();
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err((self.span(), "invalid JSON exponent".into()));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.bump();
            }
        }
        Ok(SpannedJson::Number(sp))
    }

    fn parse_hex4(&mut self) -> Result<u16, (Span, String)> {
        let sp = self.span();
        let mut val: u16 = 0;
        for _ in 0..4 {
            let b = self
                .bump()
                .ok_or_else(|| (sp, "truncated \\u escape in JSON string".to_string()))?;
            let d = match b {
                b'0'..=b'9' => (b - b'0') as u16,
                b'a'..=b'f' => (b - b'a' + 10) as u16,
                b'A'..=b'F' => (b - b'A' + 10) as u16,
                _ => return Err((sp, "invalid hex digit in \\u escape".into())),
            };
            val = (val << 4) | d;
        }
        Ok(val)
    }

    fn parse_string(&mut self) -> Result<String, (Span, String)> {
        let start_sp = self.span();
        if self.bump() != Some(b'"') {
            return Err((start_sp, "expected opening `\"`".into()));
        }
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.bump();
                return Ok(out);
            }
            if b == b'\\' {
                self.bump();
                let esc_sp = self.span();
                let esc = self
                    .bump()
                    .ok_or_else(|| (esc_sp, "unterminated escape in JSON string".to_string()))?;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000c}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let u1 = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&u1) {
                            if self.bump() != Some(b'\\') || self.bump() != Some(b'u') {
                                return Err((
                                    esc_sp,
                                    "unpaired high surrogate in JSON string".into(),
                                ));
                            }
                            let u2 = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&u2) {
                                return Err((
                                    esc_sp,
                                    "invalid low surrogate in JSON string".into(),
                                ));
                            }
                            let cp =
                                0x10000 + ((((u1 as u32) - 0xD800) << 10) | ((u2 as u32) - 0xDC00));
                            let ch = char::from_u32(cp).ok_or_else(|| {
                                (esc_sp, "invalid Unicode surrogate pair".to_string())
                            })?;
                            out.push(ch);
                        } else if (0xDC00..=0xDFFF).contains(&u1) {
                            return Err((esc_sp, "unexpected unpaired low surrogate".into()));
                        } else {
                            let ch = char::from_u32(u1 as u32)
                                .ok_or_else(|| (esc_sp, "invalid Unicode scalar".to_string()))?;
                            out.push(ch);
                        }
                    }
                    other => {
                        return Err((
                            esc_sp,
                            format!("invalid escape `\\{}` in JSON string", other as char),
                        ));
                    }
                }
            } else if b < 0x20 {
                return Err((
                    self.span(),
                    "unescaped control character in JSON string".into(),
                ));
            } else {
                // Copy full UTF-8 scalar cleanly while maintaining column count.
                let tail = &self.bytes[self.pos..];
                let s = std::str::from_utf8(tail)
                    .map_err(|_| (self.span(), "invalid UTF-8 in JSON string".to_string()))?;
                let ch = s.chars().next().unwrap();
                let clen = ch.len_utf8();
                self.pos += clen;
                self.col += 1;
                out.push(ch);
            }
        }
        Err((start_sp, "unterminated JSON string".into()))
    }

    fn parse_array(&mut self) -> Result<SpannedJson, (Span, String)> {
        let sp = self.span();
        self.bump(); // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.bump();
            return Ok(SpannedJson::Array(items, sp));
        }
        loop {
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.bump();
                }
                Some(b']') => {
                    self.bump();
                    return Ok(SpannedJson::Array(items, sp));
                }
                _ => return Err((self.span(), "expected `,` or `]` in JSON array".into())),
            }
        }
    }

    fn parse_object(&mut self) -> Result<SpannedJson, (Span, String)> {
        let sp = self.span();
        self.bump(); // '{'
        let mut entries = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.bump();
            return Ok(SpannedJson::Object(entries, sp));
        }
        loop {
            self.skip_ws();
            let ksp = self.span();
            if self.peek() != Some(b'"') {
                return Err((ksp, "expected string key in JSON object".into()));
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.bump() != Some(b':') {
                return Err((self.span(), "expected `:` after JSON object key".into()));
            }
            let val = self.parse_value()?;
            entries.push((key, ksp, val));
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.bump();
                }
                Some(b'}') => {
                    self.bump();
                    return Ok(SpannedJson::Object(entries, sp));
                }
                _ => return Err((self.span(), "expected `,` or `}` in JSON object".into())),
            }
        }
    }
}

#[derive(Clone, Debug)]
struct CatalogDiagnostic {
    code: &'static str,
    file: String,
    message_id: Option<String>,
    line: usize,
    column: usize,
    message: String,
}

impl CatalogDiagnostic {
    fn to_json(&self) -> JsonVal {
        let mut fields = vec![
            ("code".to_string(), JsonVal::Str(self.code.to_string())),
            ("file".to_string(), JsonVal::Str(self.file.clone())),
            ("line".to_string(), JsonVal::Int(self.line as i128)),
            ("column".to_string(), JsonVal::Int(self.column as i128)),
            ("message".to_string(), JsonVal::Str(self.message.clone())),
        ];
        if let Some(id) = &self.message_id {
            fields.insert(2, ("message_id".to_string(), JsonVal::Str(id.clone())));
        }
        JsonVal::Object(fields.into_iter().collect())
    }

    fn display_line(&self) -> String {
        match &self.message_id {
            Some(id) => format!(
                "error[{}] {}:{}:{} ({}): {}",
                self.code, self.file, self.line, self.column, id, self.message
            ),
            None => format!(
                "error[{}] {}:{}:{}: {}",
                self.code, self.file, self.line, self.column, self.message
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlaceholderType {
    Text,
    Int,
    Decimal,
    Plural,
    Currency,
    Date,
}

impl PlaceholderType {
    fn from_str(s: &str) -> Option<Self> {
        match s {
            "text" => Some(Self::Text),
            "int" => Some(Self::Int),
            "decimal" => Some(Self::Decimal),
            "plural" => Some(Self::Plural),
            "currency" => Some(Self::Currency),
            "date" => Some(Self::Date),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Int => "int",
            Self::Decimal => "decimal",
            Self::Plural => "plural",
            Self::Currency => "currency",
            Self::Date => "date",
        }
    }

    fn code(self) -> u32 {
        match self {
            Self::Text => 0,
            Self::Int => 1,
            Self::Decimal => 2,
            Self::Plural => 3,
            Self::Currency => 4,
            Self::Date => 5,
        }
    }

    fn is_numeric_selector(self) -> bool {
        matches!(self, Self::Plural | Self::Decimal | Self::Int)
    }

    fn trout_param_type(self) -> &'static str {
        match self {
            Self::Text => "Str",
            Self::Int => "i64",
            Self::Decimal | Self::Plural => "provider::DecimalAmount",
            Self::Currency => "provider::CurrencyAmount",
            Self::Date => "provider::ZonedDateInput",
        }
    }

    fn trout_value_ctor(self) -> &'static str {
        match self {
            Self::Text => "provider::MsgText",
            Self::Int => "provider::MsgInt",
            Self::Decimal | Self::Plural => "provider::MsgDecimal",
            Self::Currency => "provider::MsgCurrency",
            Self::Date => "provider::MsgZonedDate",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum PluralCat {
    Zero = 0,
    One = 1,
    Two = 2,
    Few = 3,
    Many = 4,
    Other = 5,
}

impl PluralCat {
    fn from_str(s: &str) -> Option<Self> {
        match s {
            "zero" => Some(Self::Zero),
            "one" => Some(Self::One),
            "two" => Some(Self::Two),
            "few" => Some(Self::Few),
            "many" => Some(Self::Many),
            "other" => Some(Self::Other),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
enum ParsedSegment {
    Literal(String),
    Placeholder {
        name: String,
        arg_idx: usize,
        ptype: PlaceholderType,
    },
}

#[derive(Clone, Debug)]
struct SourceMessageSchema {
    id: String,
    required: bool,
    placeholders: BTreeMap<String, PlaceholderType>,
    placeholder_order: Vec<(String, PlaceholderType)>,
    is_plural: bool,
    selector_name: Option<String>,
}

#[derive(Clone, Debug)]
struct CompiledMessageEntry {
    is_plural: bool,
    sel_arg_idx: Option<usize>,
    sel_name: Option<String>,
    branches: BTreeMap<PluralCat, Vec<ParsedSegment>>,
}

#[derive(Clone, Debug)]
struct CompiledCatalogData {
    catalog_id: String,
    source_locale: String,
    selected_locales: Vec<String>,
    fallbacks: BTreeMap<String, String>,
    source_messages: BTreeMap<String, SourceMessageSchema>,
    locale_messages: BTreeMap<String, BTreeMap<String, CompiledMessageEntry>>,
}

fn is_valid_bcp47_tag(tag: &str) -> bool {
    if tag.is_empty() || tag.len() > 128 {
        return false;
    }
    let parts: Vec<&str> = tag.split('-').collect();
    if parts.is_empty() || parts.len() > 32 {
        return false;
    }
    let first = parts[0];
    if first.is_empty() || first.len() > 8 || !first.bytes().all(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    if first.len() == 1 && !matches!(first, "x" | "X" | "i" | "I") {
        return false;
    }
    for (idx, sub) in parts.iter().enumerate() {
        if sub.is_empty() || sub.len() > 8 || !sub.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return false;
        }
        // Reject dangling singleton at the end of a tag.
        if idx + 1 == parts.len() && sub.len() == 1 && parts.len() > 1 {
            // Single-char subtag allowed only inside private-use `-x-...`.
            let in_private = parts[..idx].iter().any(|p| p.eq_ignore_ascii_case("x"));
            if !in_private {
                return false;
            }
        }
    }
    true
}

fn is_valid_message_id(id: &str) -> bool {
    if id.is_empty() || id.len() > 128 {
        return false;
    }
    let bytes = id.as_bytes();
    if !bytes[0].is_ascii_lowercase() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_valid_placeholder_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 64 {
        return false;
    }
    if TROUT_RESERVED_KEYWORDS.contains(&name) {
        return false;
    }
    let bytes = name.as_bytes();
    if !bytes[0].is_ascii_lowercase() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}

fn sanitize_binding_name(id: &str) -> String {
    let mut out = String::from("msg_");
    for ch in id.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push('_');
        }
    }
    out
}

fn obj_get<'a>(
    entries: &'a [(String, Span, SpannedJson)],
    key: &str,
) -> Option<(Span, &'a SpannedJson)> {
    entries
        .iter()
        .find(|(k, _, _)| k == key)
        .map(|(_, sp, v)| (*sp, v))
}

fn parse_pattern(
    pattern: &str,
    file: &str,
    msg_id: &str,
    sp: Span,
    placeholders: &BTreeMap<String, (usize, PlaceholderType)>,
    diags: &mut Vec<CatalogDiagnostic>,
) -> Vec<ParsedSegment> {
    let mut segs = Vec::new();
    let mut lit = String::new();
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '{' {
            if i + 1 < chars.len() && chars[i + 1] == '{' {
                lit.push('{');
                i += 2;
                continue;
            }
            if !lit.is_empty() {
                segs.push(ParsedSegment::Literal(std::mem::take(&mut lit)));
            }
            let start = i + 1;
            let mut end = start;
            while end < chars.len() && chars[end] != '}' && chars[end] != '{' {
                end += 1;
            }
            if end >= chars.len() || chars[end] != '}' {
                diags.push(CatalogDiagnostic {
                    code: "I18N007",
                    file: file.to_string(),
                    message_id: Some(msg_id.to_string()),
                    line: sp.line,
                    column: sp.col,
                    message: format!("unmatched `{{` in message pattern for `{msg_id}`"),
                });
                break;
            }
            let inner: String = chars[start..end].iter().collect();
            if inner.is_empty() {
                diags.push(CatalogDiagnostic {
                    code: "I18N007",
                    file: file.to_string(),
                    message_id: Some(msg_id.to_string()),
                    line: sp.line,
                    column: sp.col,
                    message: format!("empty placeholder `{{}}` in message `{msg_id}`"),
                });
            } else if !inner
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            {
                diags.push(CatalogDiagnostic {
                    code: "I18N007",
                    file: file.to_string(),
                    message_id: Some(msg_id.to_string()),
                    line: sp.line,
                    column: sp.col,
                    message: format!(
                        "invalid placeholder `{{{inner}}}` in message `{msg_id}`: arbitrary runtime expressions are not allowed"
                    ),
                });
            } else if let Some(&(arg_idx, ptype)) = placeholders.get(&inner) {
                segs.push(ParsedSegment::Placeholder {
                    name: inner,
                    arg_idx,
                    ptype,
                });
            } else {
                diags.push(CatalogDiagnostic {
                    code: "I18N006",
                    file: file.to_string(),
                    message_id: Some(msg_id.to_string()),
                    line: sp.line,
                    column: sp.col,
                    message: format!(
                        "undeclared placeholder `{{{inner}}}` in message `{msg_id}` (does not match source locale schema)"
                    ),
                });
            }
            i = end + 1;
        } else if ch == '}' {
            if i + 1 < chars.len() && chars[i + 1] == '}' {
                lit.push('}');
                i += 2;
                continue;
            }
            diags.push(CatalogDiagnostic {
                code: "I18N007",
                file: file.to_string(),
                message_id: Some(msg_id.to_string()),
                line: sp.line,
                column: sp.col,
                message: format!("unmatched `}}` in message pattern for `{msg_id}`"),
            });
            i += 1;
        } else {
            lit.push(ch);
            i += 1;
        }
    }
    if !lit.is_empty() {
        segs.push(ParsedSegment::Literal(lit));
    }
    segs
}

fn check_fallback_cycles(
    fallbacks: &BTreeMap<String, (String, Span)>,
    manifest_label: &str,
    diags: &mut Vec<CatalogDiagnostic>,
) {
    let mut visited_global: BTreeSet<String> = BTreeSet::new();
    for (start_locale, (_, start_sp)) in fallbacks {
        if visited_global.contains(start_locale) {
            continue;
        }
        let mut chain: Vec<String> = Vec::new();
        let mut pos_in_chain: BTreeMap<String, usize> = BTreeMap::new();
        let mut cur = start_locale.clone();
        loop {
            if let Some(&cycle_start) = pos_in_chain.get(&cur) {
                let mut cycle: Vec<String> = chain[cycle_start..].to_vec();
                cycle.push(cur.clone());
                diags.push(CatalogDiagnostic {
                    code: "I18N011",
                    file: manifest_label.to_string(),
                    message_id: None,
                    line: start_sp.line,
                    column: start_sp.col,
                    message: format!("fallback cycle detected: {}", cycle.join(" -> ")),
                });
                break;
            }
            if visited_global.contains(&cur) {
                break;
            }
            pos_in_chain.insert(cur.clone(), chain.len());
            chain.push(cur.clone());
            visited_global.insert(cur.clone());
            match fallbacks.get(&cur) {
                Some((next, _)) => {
                    cur = next.clone();
                }
                None => break,
            }
        }
    }
}

fn parse_and_validate_catalog(
    manifest_path: &Path,
    target_locales_filter: Option<&[String]>,
) -> Result<CompiledCatalogData, Vec<CatalogDiagnostic>> {
    let mut diags = Vec::new();
    let manifest_label = manifest_path.display().to_string();
    let manifest_src = match fs::read_to_string(manifest_path) {
        Ok(s) => s,
        Err(e) => {
            diags.push(CatalogDiagnostic {
                code: "I18N001",
                file: manifest_label,
                message_id: None,
                line: 1,
                column: 1,
                message: format!("failed to read catalog manifest: {e}"),
            });
            return Err(diags);
        }
    };
    let root = match JsonParser::new(&manifest_src).parse_root() {
        Ok(v) => v,
        Err((sp, msg)) => {
            diags.push(CatalogDiagnostic {
                code: "I18N001",
                file: manifest_label,
                message_id: None,
                line: sp.line,
                column: sp.col,
                message: format!("invalid JSON in catalog manifest: {msg}"),
            });
            return Err(diags);
        }
    };
    let Some(root_entries) = root.as_object() else {
        diags.push(CatalogDiagnostic {
            code: "I18N001",
            file: manifest_label,
            message_id: None,
            line: root.span().line,
            column: root.span().col,
            message: "catalog manifest root must be a JSON object".into(),
        });
        return Err(diags);
    };

    // Check schema version.
    match obj_get(root_entries, "schema") {
        Some((_, v)) if v.as_str() == Some(CATALOG_MANIFEST_SCHEMA) => {}
        Some((sp, _)) => {
            diags.push(CatalogDiagnostic {
                code: "I18N001",
                file: manifest_label.clone(),
                message_id: None,
                line: sp.line,
                column: sp.col,
                message: format!("manifest `schema` must be `{CATALOG_MANIFEST_SCHEMA}`"),
            });
        }
        None => {
            diags.push(CatalogDiagnostic {
                code: "I18N001",
                file: manifest_label.clone(),
                message_id: None,
                line: 1,
                column: 1,
                message: format!(
                    "manifest is missing required `schema` (`{CATALOG_MANIFEST_SCHEMA}`)"
                ),
            });
        }
    }

    let catalog_id = match obj_get(root_entries, "catalog_id") {
        Some((_, v)) if v.as_str().is_some_and(|s| !s.is_empty()) => {
            v.as_str().unwrap().to_string()
        }
        Some((sp, _)) => {
            diags.push(CatalogDiagnostic {
                code: "I18N001",
                file: manifest_label.clone(),
                message_id: None,
                line: sp.line,
                column: sp.col,
                message: "manifest `catalog_id` must be a non-empty string".into(),
            });
            String::new()
        }
        None => {
            diags.push(CatalogDiagnostic {
                code: "I18N001",
                file: manifest_label.clone(),
                message_id: None,
                line: 1,
                column: 1,
                message: "manifest is missing required `catalog_id`".into(),
            });
            String::new()
        }
    };

    let source_locale = match obj_get(root_entries, "source_locale") {
        Some((sp, v)) => match v.as_str() {
            Some(s) if is_valid_bcp47_tag(s) => s.to_string(),
            _ => {
                diags.push(CatalogDiagnostic {
                    code: "I18N002",
                    file: manifest_label.clone(),
                    message_id: None,
                    line: sp.line,
                    column: sp.col,
                    message: "manifest `source_locale` must be a valid BCP 47 language tag".into(),
                });
                String::new()
            }
        },
        None => {
            diags.push(CatalogDiagnostic {
                code: "I18N001",
                file: manifest_label.clone(),
                message_id: None,
                line: 1,
                column: 1,
                message: "manifest is missing required `source_locale`".into(),
            });
            String::new()
        }
    };

    // Parse configured locales list.
    let mut configured_locales: BTreeSet<String> = BTreeSet::new();
    match obj_get(root_entries, "locales") {
        Some((sp, v)) => {
            if let Some(arr) = v.as_array() {
                if arr.is_empty() {
                    diags.push(CatalogDiagnostic {
                        code: "I18N001",
                        file: manifest_label.clone(),
                        message_id: None,
                        line: sp.line,
                        column: sp.col,
                        message: "manifest `locales` must contain at least one locale".into(),
                    });
                }
                for item in arr {
                    let isp = item.span();
                    match item.as_str() {
                        Some(loc) if is_valid_bcp47_tag(loc) => {
                            configured_locales.insert(loc.to_string());
                        }
                        _ => {
                            diags.push(CatalogDiagnostic {
                                code: "I18N002",
                                file: manifest_label.clone(),
                                message_id: None,
                                line: isp.line,
                                column: isp.col,
                                message: "invalid BCP 47 locale tag in manifest `locales`".into(),
                            });
                        }
                    }
                }
            } else {
                diags.push(CatalogDiagnostic {
                    code: "I18N001",
                    file: manifest_label.clone(),
                    message_id: None,
                    line: sp.line,
                    column: sp.col,
                    message: "manifest `locales` must be an array of BCP 47 strings".into(),
                });
            }
        }
        None => {
            diags.push(CatalogDiagnostic {
                code: "I18N001",
                file: manifest_label.clone(),
                message_id: None,
                line: 1,
                column: 1,
                message: "manifest is missing required `locales` array".into(),
            });
        }
    }

    if !source_locale.is_empty() && !configured_locales.contains(&source_locale) {
        diags.push(CatalogDiagnostic {
            code: "I18N012",
            file: manifest_label.clone(),
            message_id: None,
            line: 1,
            column: 1,
            message: format!(
                "source locale `{source_locale}` must be listed in manifest `locales`"
            ),
        });
    }

    // Parse optional explicit fallbacks and check cycles.
    let mut fallbacks_spanned: BTreeMap<String, (String, Span)> = BTreeMap::new();
    if let Some((fsp, fval)) = obj_get(root_entries, "fallbacks") {
        if let Some(fentries) = fval.as_object() {
            for (from, ksp, to_val) in fentries {
                if fallbacks_spanned.contains_key(from) {
                    diags.push(CatalogDiagnostic {
                        code: "I18N001",
                        file: manifest_label.clone(),
                        message_id: None,
                        line: ksp.line,
                        column: ksp.col,
                        message: format!("duplicate fallback rule for locale `{from}`"),
                    });
                    continue;
                }
                if !is_valid_bcp47_tag(from) {
                    diags.push(CatalogDiagnostic {
                        code: "I18N002",
                        file: manifest_label.clone(),
                        message_id: None,
                        line: ksp.line,
                        column: ksp.col,
                        message: format!("invalid BCP 47 locale `{from}` in `fallbacks`"),
                    });
                    continue;
                }
                match to_val.as_str() {
                    Some(to) if is_valid_bcp47_tag(to) => {
                        if !configured_locales.contains(to) {
                            diags.push(CatalogDiagnostic {
                                code: "I18N012",
                                file: manifest_label.clone(),
                                message_id: None,
                                line: to_val.span().line,
                                column: to_val.span().col,
                                message: format!(
                                    "fallback target locale `{to}` for `{from}` is not in manifest `locales`"
                                ),
                            });
                        }
                        fallbacks_spanned.insert(from.clone(), (to.to_string(), *ksp));
                    }
                    _ => {
                        diags.push(CatalogDiagnostic {
                            code: "I18N002",
                            file: manifest_label.clone(),
                            message_id: None,
                            line: to_val.span().line,
                            column: to_val.span().col,
                            message: format!("invalid fallback target locale for `{from}`"),
                        });
                    }
                }
            }
        } else {
            diags.push(CatalogDiagnostic {
                code: "I18N001",
                file: manifest_label.clone(),
                message_id: None,
                line: fsp.line,
                column: fsp.col,
                message: "manifest `fallbacks` must be a JSON object".into(),
            });
        }
    }
    check_fallback_cycles(&fallbacks_spanned, &manifest_label, &mut diags);

    // Parse locale file mappings.
    let manifest_dir = manifest_path.parent().unwrap_or_else(|| Path::new("."));
    let mut locale_files: BTreeMap<String, (PathBuf, Span)> = BTreeMap::new();
    match obj_get(root_entries, "files") {
        Some((sp, v)) => {
            if let Some(entries) = v.as_object() {
                for (loc, ksp, path_val) in entries {
                    if let Some(rel) = path_val.as_str() {
                        locale_files.insert(loc.clone(), (manifest_dir.join(rel), *ksp));
                    } else {
                        diags.push(CatalogDiagnostic {
                            code: "I18N001",
                            file: manifest_label.clone(),
                            message_id: None,
                            line: path_val.span().line,
                            column: path_val.span().col,
                            message: format!("file path for locale `{loc}` must be a string"),
                        });
                    }
                }
            } else {
                diags.push(CatalogDiagnostic {
                    code: "I18N001",
                    file: manifest_label.clone(),
                    message_id: None,
                    line: sp.line,
                    column: sp.col,
                    message: "manifest `files` must be a JSON object mapping locale to file path"
                        .into(),
                });
            }
        }
        None => {
            diags.push(CatalogDiagnostic {
                code: "I18N001",
                file: manifest_label.clone(),
                message_id: None,
                line: 1,
                column: 1,
                message: "manifest is missing required `files` mapping".into(),
            });
        }
    }

    // Validate target locale filter if provided.
    let selected_locales: Vec<String> = match target_locales_filter {
        Some(filter) => {
            let mut sel = BTreeSet::new();
            for loc in filter {
                if !configured_locales.contains(loc) {
                    diags.push(CatalogDiagnostic {
                        code: "I18N012",
                        file: manifest_label.clone(),
                        message_id: None,
                        line: 1,
                        column: 1,
                        message: format!(
                            "requested target locale `{loc}` is not configured in manifest `locales`"
                        ),
                    });
                } else {
                    sel.insert(loc.clone());
                }
            }
            sel.into_iter().collect()
        }
        None => configured_locales.iter().cloned().collect(),
    };

    if !diags.is_empty() {
        return Err(diags);
    }

    // Load all configured locale JSON files first.
    let mut parsed_locale_roots: BTreeMap<String, (String, SpannedJson)> = BTreeMap::new();
    for loc in &configured_locales {
        let Some((path, sp)) = locale_files.get(loc) else {
            diags.push(CatalogDiagnostic {
                code: "I18N012",
                file: manifest_label.clone(),
                message_id: None,
                line: 1,
                column: 1,
                message: format!("manifest `files` is missing an entry for locale `{loc}`"),
            });
            continue;
        };
        let file_label = path.display().to_string();
        let src = match fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) => {
                diags.push(CatalogDiagnostic {
                    code: "I18N001",
                    file: file_label,
                    message_id: None,
                    line: sp.line,
                    column: sp.col,
                    message: format!("failed to read catalog file for locale `{loc}`: {e}"),
                });
                continue;
            }
        };
        match JsonParser::new(&src).parse_root() {
            Ok(v) => {
                parsed_locale_roots.insert(loc.clone(), (file_label, v));
            }
            Err((err_sp, msg)) => {
                diags.push(CatalogDiagnostic {
                    code: "I18N001",
                    file: file_label,
                    message_id: None,
                    line: err_sp.line,
                    column: err_sp.col,
                    message: format!("invalid JSON in locale `{loc}` catalog: {msg}"),
                });
            }
        }
    }

    if !diags.is_empty() {
        return Err(diags);
    }

    // Step 1: Parse and validate source locale schema & messages.
    let mut source_messages: BTreeMap<String, SourceMessageSchema> = BTreeMap::new();
    let mut locale_messages: BTreeMap<String, BTreeMap<String, CompiledMessageEntry>> =
        BTreeMap::new();

    {
        let (src_file, src_root) = parsed_locale_roots.get(&source_locale).unwrap();
        let src_entries = parse_locale_file_messages(
            src_file,
            &source_locale,
            src_root,
            None,
            &mut source_messages,
            &mut diags,
        );
        locale_messages.insert(source_locale.clone(), src_entries);
    }

    // Check sanitized binding name collisions across source message IDs.
    let mut binding_owners: BTreeMap<String, String> = BTreeMap::new();
    for id in source_messages.keys() {
        let bname = sanitize_binding_name(id);
        if let Some(prev) = binding_owners.insert(bname.clone(), id.clone()) {
            diags.push(CatalogDiagnostic {
                code: "I18N003",
                file: manifest_label.clone(),
                message_id: Some(id.clone()),
                line: 1,
                column: 1,
                message: format!(
                    "message ID `{id}` collides with `{prev}` on generated binding name `{bname}`"
                ),
            });
        }
    }

    // Step 2: Validate every non-source configured locale against the source schema.
    for loc in &configured_locales {
        if loc == &source_locale {
            continue;
        }
        let (loc_file, loc_root) = parsed_locale_roots.get(loc).unwrap();
        let mut dummy_schema = BTreeMap::new();
        let entries = parse_locale_file_messages(
            loc_file,
            loc,
            loc_root,
            Some(&source_messages),
            &mut dummy_schema,
            &mut diags,
        );
        // Check missing mandatory translations (`required: true`).
        for (id, schema) in &source_messages {
            if schema.required && !entries.contains_key(id) {
                diags.push(CatalogDiagnostic {
                    code: "I18N005",
                    file: loc_file.clone(),
                    message_id: Some(id.clone()),
                    line: 1,
                    column: 1,
                    message: format!("missing mandatory translation for `{id}` in locale `{loc}`"),
                });
            }
        }
        locale_messages.insert(loc.clone(), entries);
    }

    if !diags.is_empty() {
        return Err(diags);
    }

    let fallbacks: BTreeMap<String, String> = fallbacks_spanned
        .into_iter()
        .map(|(k, (v, _))| (k, v))
        .collect();

    Ok(CompiledCatalogData {
        catalog_id,
        source_locale,
        selected_locales,
        fallbacks,
        source_messages,
        locale_messages,
    })
}

fn parse_locale_file_messages(
    file: &str,
    expected_locale: &str,
    root: &SpannedJson,
    source_schema: Option<&BTreeMap<String, SourceMessageSchema>>,
    out_source_schema: &mut BTreeMap<String, SourceMessageSchema>,
    diags: &mut Vec<CatalogDiagnostic>,
) -> BTreeMap<String, CompiledMessageEntry> {
    let mut compiled = BTreeMap::new();
    let Some(root_entries) = root.as_object() else {
        diags.push(CatalogDiagnostic {
            code: "I18N001",
            file: file.to_string(),
            message_id: None,
            line: root.span().line,
            column: root.span().col,
            message: "locale catalog file root must be a JSON object".into(),
        });
        return compiled;
    };

    if let Some((lsp, lval)) = obj_get(root_entries, "locale")
        && lval.as_str() != Some(expected_locale)
    {
        diags.push(CatalogDiagnostic {
            code: "I18N002",
            file: file.to_string(),
            message_id: None,
            line: lsp.line,
            column: lsp.col,
            message: format!(
                "catalog file `locale` does not match manifest locale `{expected_locale}`"
            ),
        });
    }

    let Some((msp, mval)) = obj_get(root_entries, "messages") else {
        diags.push(CatalogDiagnostic {
            code: "I18N001",
            file: file.to_string(),
            message_id: None,
            line: 1,
            column: 1,
            message: "locale catalog file is missing required `messages` object".into(),
        });
        return compiled;
    };
    let Some(msg_entries) = mval.as_object() else {
        diags.push(CatalogDiagnostic {
            code: "I18N001",
            file: file.to_string(),
            message_id: None,
            line: msp.line,
            column: msp.col,
            message: "`messages` must be a JSON object".into(),
        });
        return compiled;
    };

    let mut seen_ids: BTreeSet<String> = BTreeSet::new();
    for (msg_id, id_sp, msg_val) in msg_entries {
        if !seen_ids.insert(msg_id.clone()) {
            diags.push(CatalogDiagnostic {
                code: "I18N003",
                file: file.to_string(),
                message_id: Some(msg_id.clone()),
                line: id_sp.line,
                column: id_sp.col,
                message: format!("duplicate message ID `{msg_id}` in locale `{expected_locale}`"),
            });
            continue;
        }
        if !is_valid_message_id(msg_id) {
            diags.push(CatalogDiagnostic {
                code: "I18N001",
                file: file.to_string(),
                message_id: Some(msg_id.clone()),
                line: id_sp.line,
                column: id_sp.col,
                message: format!(
                    "invalid message ID `{msg_id}` (must match `[a-z][a-z0-9._-]*`, max 128 bytes)"
                ),
            });
            continue;
        }
        let Some(fields) = msg_val.as_object() else {
            diags.push(CatalogDiagnostic {
                code: "I18N001",
                file: file.to_string(),
                message_id: Some(msg_id.clone()),
                line: msg_val.span().line,
                column: msg_val.span().col,
                message: format!("message `{msg_id}` must be a JSON object"),
            });
            continue;
        };

        // Parse declared placeholders if present.
        let mut declared_ph: Option<BTreeMap<String, PlaceholderType>> = None;
        if let Some((psp, pval)) = obj_get(fields, "placeholders") {
            if let Some(pentries) = pval.as_object() {
                let mut map = BTreeMap::new();
                for (pname, pn_sp, pt_val) in pentries {
                    if map.contains_key(pname) {
                        diags.push(CatalogDiagnostic {
                            code: "I18N006",
                            file: file.to_string(),
                            message_id: Some(msg_id.clone()),
                            line: pn_sp.line,
                            column: pn_sp.col,
                            message: format!(
                                "duplicate placeholder `{pname}` in message `{msg_id}`"
                            ),
                        });
                        continue;
                    }
                    if !is_valid_placeholder_name(pname) {
                        diags.push(CatalogDiagnostic {
                            code: "I18N006",
                            file: file.to_string(),
                            message_id: Some(msg_id.clone()),
                            line: pn_sp.line,
                            column: pn_sp.col,
                            message: format!(
                                "invalid placeholder name `{pname}` in message `{msg_id}`"
                            ),
                        });
                        continue;
                    }
                    match pt_val.as_str().and_then(PlaceholderType::from_str) {
                        Some(pt) => {
                            map.insert(pname.clone(), pt);
                        }
                        None => {
                            diags.push(CatalogDiagnostic {
                                code: "I18N006",
                                file: file.to_string(),
                                message_id: Some(msg_id.clone()),
                                line: pt_val.span().line,
                                column: pt_val.span().col,
                                message: format!(
                                    "invalid placeholder type for `{pname}` in `{msg_id}` (expected text|int|decimal|plural|currency|date)"
                                ),
                            });
                        }
                    }
                }
                declared_ph = Some(map);
            } else {
                diags.push(CatalogDiagnostic {
                    code: "I18N006",
                    file: file.to_string(),
                    message_id: Some(msg_id.clone()),
                    line: psp.line,
                    column: psp.col,
                    message: format!("`placeholders` on `{msg_id}` must be a JSON object"),
                });
            }
        }

        let has_text = obj_get(fields, "text");
        let has_plural = obj_get(fields, "plural");
        if has_text.is_some() && has_plural.is_some() {
            diags.push(CatalogDiagnostic {
                code: "I18N010",
                file: file.to_string(),
                message_id: Some(msg_id.clone()),
                line: id_sp.line,
                column: id_sp.col,
                message: format!("message `{msg_id}` cannot specify both `text` and `plural`"),
            });
            continue;
        }
        if has_text.is_none() && has_plural.is_none() {
            diags.push(CatalogDiagnostic {
                code: "I18N010",
                file: file.to_string(),
                message_id: Some(msg_id.clone()),
                line: id_sp.line,
                column: id_sp.col,
                message: format!("message `{msg_id}` must specify either `text` or `plural`"),
            });
            continue;
        }

        // Determine placeholder table (from source schema if validating a target locale).
        let ph_indexed: BTreeMap<String, (usize, PlaceholderType)> = if let Some(src_map) =
            source_schema
        {
            let Some(src_msg) = src_map.get(msg_id) else {
                diags.push(CatalogDiagnostic {
                    code: "I18N004",
                    file: file.to_string(),
                    message_id: Some(msg_id.clone()),
                    line: id_sp.line,
                    column: id_sp.col,
                    message: format!(
                        "unknown message ID `{msg_id}` in locale `{expected_locale}` (not declared in source locale)"
                    ),
                });
                continue;
            };
            // Check placeholder drift if target locale declared `placeholders`.
            if let Some(target_ph) = &declared_ph {
                for (name, ttype) in target_ph {
                    match src_msg.placeholders.get(name) {
                        None => {
                            diags.push(CatalogDiagnostic {
                                code: "I18N006",
                                file: file.to_string(),
                                message_id: Some(msg_id.clone()),
                                line: id_sp.line,
                                column: id_sp.col,
                                message: format!(
                                    "placeholder drift in `{msg_id}` ({expected_locale}): placeholder `{name}` does not exist in source locale"
                                ),
                            });
                        }
                        Some(&stype) if stype != *ttype => {
                            diags.push(CatalogDiagnostic {
                                code: "I18N006",
                                file: file.to_string(),
                                message_id: Some(msg_id.clone()),
                                line: id_sp.line,
                                column: id_sp.col,
                                message: format!(
                                    "placeholder type drift in `{msg_id}` ({expected_locale}): `{name}` is `{}` but source locale declares `{}`",
                                    ttype.name(),
                                    stype.name()
                                ),
                            });
                        }
                        _ => {}
                    }
                }
                for name in src_msg.placeholders.keys() {
                    if !target_ph.contains_key(name) {
                        diags.push(CatalogDiagnostic {
                            code: "I18N006",
                            file: file.to_string(),
                            message_id: Some(msg_id.clone()),
                            line: id_sp.line,
                            column: id_sp.col,
                            message: format!(
                                "placeholder drift in `{msg_id}` ({expected_locale}): missing source placeholder `{name}`"
                            ),
                        });
                    }
                }
            }
            if src_msg.is_plural != has_plural.is_some() {
                diags.push(CatalogDiagnostic {
                    code: "I18N010",
                    file: file.to_string(),
                    message_id: Some(msg_id.clone()),
                    line: id_sp.line,
                    column: id_sp.col,
                    message: format!(
                        "plural structure drift in `{msg_id}` ({expected_locale}): does not match source locale"
                    ),
                });
                continue;
            }
            src_msg
                .placeholder_order
                .iter()
                .enumerate()
                .map(|(i, (n, t))| (n.clone(), (i, *t)))
                .collect()
        } else {
            let ph_map = declared_ph.unwrap_or_default();
            ph_map
                .iter()
                .enumerate()
                .map(|(i, (n, &t))| (n.clone(), (i, t)))
                .collect()
        };

        let required = match obj_get(fields, "required") {
            Some((_, v)) => match v.as_bool() {
                Some(b) => b,
                None => {
                    diags.push(CatalogDiagnostic {
                        code: "I18N001",
                        file: file.to_string(),
                        message_id: Some(msg_id.clone()),
                        line: v.span().line,
                        column: v.span().col,
                        message: format!("`required` on `{msg_id}` must be a boolean"),
                    });
                    true
                }
            },
            None => true,
        };

        if let Some((_, text_val)) = has_text {
            let Some(pat) = text_val.as_str() else {
                diags.push(CatalogDiagnostic {
                    code: "I18N001",
                    file: file.to_string(),
                    message_id: Some(msg_id.clone()),
                    line: text_val.span().line,
                    column: text_val.span().col,
                    message: format!("`text` on `{msg_id}` must be a string"),
                });
                continue;
            };
            let segs = parse_pattern(pat, file, msg_id, text_val.span(), &ph_indexed, diags);
            let mut branches = BTreeMap::new();
            branches.insert(PluralCat::Other, segs);
            if source_schema.is_none() {
                let mut order = Vec::new();
                let mut ph_map = BTreeMap::new();
                for (name, &(idx, pt)) in &ph_indexed {
                    order.push((idx, name.clone(), pt));
                    ph_map.insert(name.clone(), pt);
                }
                order.sort_by_key(|(idx, _, _)| *idx);
                out_source_schema.insert(
                    msg_id.clone(),
                    SourceMessageSchema {
                        id: msg_id.clone(),
                        required,
                        placeholders: ph_map,
                        placeholder_order: order.into_iter().map(|(_, n, t)| (n, t)).collect(),
                        is_plural: false,
                        selector_name: None,
                    },
                );
            }
            compiled.insert(
                msg_id.clone(),
                CompiledMessageEntry {
                    is_plural: false,
                    sel_arg_idx: None,
                    sel_name: None,
                    branches,
                },
            );
        } else if let Some((pl_sp, pl_val)) = has_plural {
            let Some(pl_fields) = pl_val.as_object() else {
                diags.push(CatalogDiagnostic {
                    code: "I18N010",
                    file: file.to_string(),
                    message_id: Some(msg_id.clone()),
                    line: pl_sp.line,
                    column: pl_sp.col,
                    message: format!("`plural` on `{msg_id}` must be a JSON object"),
                });
                continue;
            };
            let selector = match obj_get(pl_fields, "selector") {
                Some((_, sv)) => match sv.as_str() {
                    Some(s) => s.to_string(),
                    None => {
                        diags.push(CatalogDiagnostic {
                            code: "I18N010",
                            file: file.to_string(),
                            message_id: Some(msg_id.clone()),
                            line: sv.span().line,
                            column: sv.span().col,
                            message: format!("`plural.selector` on `{msg_id}` must be a string"),
                        });
                        continue;
                    }
                },
                None => {
                    diags.push(CatalogDiagnostic {
                        code: "I18N010",
                        file: file.to_string(),
                        message_id: Some(msg_id.clone()),
                        line: pl_sp.line,
                        column: pl_sp.col,
                        message: format!("`plural` on `{msg_id}` is missing `selector`"),
                    });
                    continue;
                }
            };
            let sel_info = match ph_indexed.get(&selector) {
                Some(&(arg_idx, ptype)) if ptype.is_numeric_selector() => Some((arg_idx, ptype)),
                Some(&(_, ptype)) => {
                    diags.push(CatalogDiagnostic {
                        code: "I18N010",
                        file: file.to_string(),
                        message_id: Some(msg_id.clone()),
                        line: pl_sp.line,
                        column: pl_sp.col,
                        message: format!(
                            "plural selector `{selector}` in `{msg_id}` has non-numeric type `{}` (expected plural|decimal|int)",
                            ptype.name()
                        ),
                    });
                    None
                }
                None => {
                    diags.push(CatalogDiagnostic {
                        code: "I18N010",
                        file: file.to_string(),
                        message_id: Some(msg_id.clone()),
                        line: pl_sp.line,
                        column: pl_sp.col,
                        message: format!(
                            "plural selector `{selector}` in `{msg_id}` is not a declared placeholder"
                        ),
                    });
                    None
                }
            };

            if let Some(src_map) = source_schema
                && let Some(src_msg) = src_map.get(msg_id)
                && src_msg.selector_name.as_deref() != Some(selector.as_str())
            {
                diags.push(CatalogDiagnostic {
                    code: "I18N010",
                    file: file.to_string(),
                    message_id: Some(msg_id.clone()),
                    line: pl_sp.line,
                    column: pl_sp.col,
                    message: format!(
                        "plural selector drift in `{msg_id}` ({expected_locale}): got `{selector}`, expected `{}`",
                        src_msg.selector_name.as_deref().unwrap_or("")
                    ),
                });
            }

            let Some((csp, cval)) = obj_get(pl_fields, "cases") else {
                diags.push(CatalogDiagnostic {
                    code: "I18N009",
                    file: file.to_string(),
                    message_id: Some(msg_id.clone()),
                    line: pl_sp.line,
                    column: pl_sp.col,
                    message: format!("`plural` on `{msg_id}` is missing `cases` object"),
                });
                continue;
            };
            let Some(case_entries) = cval.as_object() else {
                diags.push(CatalogDiagnostic {
                    code: "I18N009",
                    file: file.to_string(),
                    message_id: Some(msg_id.clone()),
                    line: csp.line,
                    column: csp.col,
                    message: format!("`plural.cases` on `{msg_id}` must be a JSON object"),
                });
                continue;
            };

            let mut branches: BTreeMap<PluralCat, Vec<ParsedSegment>> = BTreeMap::new();
            for (cat_str, cat_sp, pat_val) in case_entries {
                let Some(cat) = PluralCat::from_str(cat_str) else {
                    diags.push(CatalogDiagnostic {
                        code: "I18N008",
                        file: file.to_string(),
                        message_id: Some(msg_id.clone()),
                        line: cat_sp.line,
                        column: cat_sp.col,
                        message: format!(
                            "invalid CLDR cardinal plural category `{cat_str}` in `{msg_id}` (allowed: zero, one, two, few, many, other)"
                        ),
                    });
                    continue;
                };
                if branches.contains_key(&cat) {
                    diags.push(CatalogDiagnostic {
                        code: "I18N010",
                        file: file.to_string(),
                        message_id: Some(msg_id.clone()),
                        line: cat_sp.line,
                        column: cat_sp.col,
                        message: format!("duplicate plural category `{cat_str}` in `{msg_id}`"),
                    });
                    continue;
                }
                let Some(pat) = pat_val.as_str() else {
                    diags.push(CatalogDiagnostic {
                        code: "I18N001",
                        file: file.to_string(),
                        message_id: Some(msg_id.clone()),
                        line: pat_val.span().line,
                        column: pat_val.span().col,
                        message: format!(
                            "plural branch `{cat_str}` on `{msg_id}` must be a string"
                        ),
                    });
                    continue;
                };
                let segs = parse_pattern(pat, file, msg_id, pat_val.span(), &ph_indexed, diags);
                branches.insert(cat, segs);
            }

            if !branches.contains_key(&PluralCat::Other) {
                diags.push(CatalogDiagnostic {
                    code: "I18N009",
                    file: file.to_string(),
                    message_id: Some(msg_id.clone()),
                    line: csp.line,
                    column: csp.col,
                    message: format!(
                        "plural message `{msg_id}` in locale `{expected_locale}` is missing mandatory `other` branch"
                    ),
                });
            }

            if source_schema.is_none() {
                let mut order = Vec::new();
                let mut ph_map = BTreeMap::new();
                for (name, &(idx, pt)) in &ph_indexed {
                    order.push((idx, name.clone(), pt));
                    ph_map.insert(name.clone(), pt);
                }
                order.sort_by_key(|(idx, _, _)| *idx);
                out_source_schema.insert(
                    msg_id.clone(),
                    SourceMessageSchema {
                        id: msg_id.clone(),
                        required,
                        placeholders: ph_map,
                        placeholder_order: order.into_iter().map(|(_, n, t)| (n, t)).collect(),
                        is_plural: true,
                        selector_name: Some(selector.clone()),
                    },
                );
            }

            compiled.insert(
                msg_id.clone(),
                CompiledMessageEntry {
                    is_plural: true,
                    sel_arg_idx: sel_info.map(|(idx, _)| idx),
                    sel_name: Some(selector),
                    branches,
                },
            );
        }
    }

    compiled
}

struct StringPoolBuilder {
    buf: String,
    index: BTreeMap<String, (usize, usize)>,
}

impl StringPoolBuilder {
    fn new() -> Self {
        Self {
            buf: String::new(),
            index: BTreeMap::new(),
        }
    }

    fn intern(&mut self, s: &str) -> (usize, usize) {
        if let Some(&loc) = self.index.get(s) {
            return loc;
        }
        let off = self.buf.len();
        self.buf.push_str(s);
        let len = s.len();
        self.index.insert(s.to_string(), (off, len));
        (off, len)
    }
}

fn push_hex6(out: &mut String, val: Option<usize>) -> Result<(), String> {
    let raw = match val {
        None => HEX_NONE,
        Some(v) => {
            if v > MAX_HEX_VAL {
                return Err(format!(
                    "packed catalog offset/count {v} exceeds 24-bit table bound"
                ));
            }
            v as u32
        }
    };
    out.push_str(&format!("{raw:06x}"));
    Ok(())
}

fn escape_trout_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn generate_trout_module(
    data: &CompiledCatalogData,
    emit_bindings: bool,
) -> Result<String, String> {
    let mut pool = StringPoolBuilder::new();
    let mut locale_table = String::new();
    let mut message_table = String::new();
    let mut branch_table = String::new();
    let mut segment_table = String::new();

    let locale_index_map: BTreeMap<String, usize> = data
        .selected_locales
        .iter()
        .enumerate()
        .map(|(i, l)| (l.clone(), i))
        .collect();

    let source_locale_index: i64 = locale_index_map
        .get(&data.source_locale)
        .map(|&i| i as i64)
        .unwrap_or(-1);

    let mut total_msgs: usize = 0;
    let mut total_branches: usize = 0;
    let mut total_segments: usize = 0;

    for loc in &data.selected_locales {
        let (tag_off, tag_len) = pool.intern(loc);
        let fallback_idx = data
            .fallbacks
            .get(loc)
            .and_then(|target| locale_index_map.get(target).copied());

        let msg_start = total_msgs;
        let msgs = data.locale_messages.get(loc).expect("validated locale");
        let msg_len = msgs.len();

        for (id, entry) in msgs {
            let (id_off, id_len) = pool.intern(id);
            let (sel_name_off, sel_name_len) = match &entry.sel_name {
                Some(name) => pool.intern(name),
                None => (0, 0),
            };
            let branch_start = total_branches;
            let branch_len = entry.branches.len();

            for (&cat, segs) in &entry.branches {
                let seg_start = total_segments;
                let seg_len = segs.len();
                for seg in segs {
                    match seg {
                        ParsedSegment::Literal(lit) => {
                            let (lit_off, lit_len) = pool.intern(lit);
                            push_hex6(&mut segment_table, Some(0))?;
                            push_hex6(&mut segment_table, Some(0))?;
                            push_hex6(&mut segment_table, Some(lit_len))?;
                            push_hex6(&mut segment_table, Some(lit_off))?;
                            push_hex6(&mut segment_table, Some(0))?;
                        }
                        ParsedSegment::Placeholder {
                            name,
                            arg_idx,
                            ptype,
                        } => {
                            let (name_off, name_len) = pool.intern(name);
                            push_hex6(&mut segment_table, Some(1))?;
                            push_hex6(&mut segment_table, Some(*arg_idx))?;
                            push_hex6(&mut segment_table, Some(ptype.code() as usize))?;
                            push_hex6(&mut segment_table, Some(name_off))?;
                            push_hex6(&mut segment_table, Some(name_len))?;
                        }
                    }
                    total_segments += 1;
                }
                push_hex6(&mut branch_table, Some(cat as usize))?;
                push_hex6(&mut branch_table, Some(seg_start))?;
                push_hex6(&mut branch_table, Some(seg_len))?;
                total_branches += 1;
            }

            push_hex6(&mut message_table, Some(id_off))?;
            push_hex6(&mut message_table, Some(id_len))?;
            push_hex6(
                &mut message_table,
                Some(if entry.is_plural { 1 } else { 0 }),
            )?;
            push_hex6(&mut message_table, entry.sel_arg_idx)?;
            push_hex6(&mut message_table, Some(sel_name_off))?;
            push_hex6(&mut message_table, Some(sel_name_len))?;
            push_hex6(&mut message_table, Some(branch_start))?;
            push_hex6(&mut message_table, Some(branch_len))?;
            total_msgs += 1;
        }

        push_hex6(&mut locale_table, Some(tag_off))?;
        push_hex6(&mut locale_table, Some(tag_len))?;
        push_hex6(&mut locale_table, fallback_idx)?;
        push_hex6(&mut locale_table, Some(msg_start))?;
        push_hex6(&mut locale_table, Some(msg_len))?;
    }

    let mut code = String::new();
    code.push_str(&format!(
        "// Generated deterministically by `trout i18n compile` ({CATALOG_MANIFEST_SCHEMA}).\n"
    ));
    code.push_str(&format!(
        "// Catalog: {} | Source locale: {} | Locales: {}\n",
        data.catalog_id,
        data.source_locale,
        data.selected_locales.join(", ")
    ));
    code.push_str("use std::i18n::catalog as i18n_catalog\n");
    code.push_str("use std::i18n::provider\n\n");

    code.push_str("/// Returns the immutable compiled catalog tables (zero allocation, zero mutable global state).\n");
    code.push_str("pub fn catalog() -> i18n_catalog::CompiledCatalog {\n");
    code.push_str(&format!(
        "    i18n_catalog::CompiledCatalog {{ schema_version: i18n_catalog::CATALOG_SCHEMA_VERSION, catalog_id: {}, source_locale: {}, source_locale_index: {}, locale_count: {}, locale_table: {}, message_table: {}, branch_table: {}, segment_table: {}, string_pool: {} }}\n",
        escape_trout_string(&data.catalog_id),
        escape_trout_string(&data.source_locale),
        source_locale_index,
        data.selected_locales.len(),
        escape_trout_string(&locale_table),
        escape_trout_string(&message_table),
        escape_trout_string(&branch_table),
        escape_trout_string(&segment_table),
        escape_trout_string(&pool.buf),
    ));
    code.push_str("}\n");

    if emit_bindings {
        for schema in data.source_messages.values() {
            let fn_name = sanitize_binding_name(&schema.id);
            let mut params = String::new();
            let mut arg_elems = Vec::new();
            for (pname, ptype) in &schema.placeholder_order {
                params.push_str(&format!(", {pname}: {}", ptype.trout_param_type()));
                arg_elems.push(format!(
                    "provider::MessageArg {{ name: {}, value: {}({pname}) }}",
                    escape_trout_string(pname),
                    ptype.trout_value_ctor()
                ));
            }
            let args_decl = if arg_elems.is_empty() {
                "    let args: Slice[provider::MessageArg] = []\n".to_string()
            } else {
                format!(
                    "    let args: Slice[provider::MessageArg] = [{}]\n",
                    arg_elems.join(", ")
                )
            };

            code.push_str(&format!(
                "\n/// Typed binding for message `{}`.\npub fn {fn_name}[P: provider::LocaleProvider](mut p: @stack, prov: P, locale: Str{params}) -> Result[i18n_catalog::RenderedMessage, provider::I18nError] @p ! Alloc(p) {{\n{args_decl}    i18n_catalog::render_message(mut p, catalog(), prov, locale, {}, args, i18n_catalog::default_render_options())\n}}\n",
                schema.id,
                escape_trout_string(&schema.id),
            ));
            code.push_str(&format!(
                "\n/// Fixed-buffer typed binding for message `{}`.\npub fn {fn_name}_into[P: provider::LocaleProvider](prov: P, locale: Str{params}, mut dst: Bytes) -> Result[i18n_catalog::RenderedInto, provider::I18nError] {{\n{args_decl}    i18n_catalog::render_message_into(catalog(), prov, locale, {}, args, i18n_catalog::default_render_options(), mut dst)\n}}\n",
                schema.id,
                escape_trout_string(&schema.id),
            ));
        }
    }

    let parsed = parse_source(&code)
        .map_err(|e| format!("failed to parse generated catalog: {}", e.message))?;
    Ok(format_source(&parsed, &code))
}

pub fn cmd_i18n(args: &[String]) -> ExitCode {
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        print_i18n_usage();
        return ExitCode::SUCCESS;
    }
    match args[0].as_str() {
        "check" => cmd_i18n_check(&args[1..]),
        "compile" => cmd_i18n_compile(&args[1..]),
        other => {
            eprintln!("error: unknown `trout i18n` subcommand `{other}`");
            print_i18n_usage();
            ExitCode::FAILURE
        }
    }
}

fn print_i18n_usage() {
    println!(
        "USAGE:\n\
         \x20 trout i18n check <manifest.json> [--locales L1,L2,...] [--json]\n\
         \x20 trout i18n compile <manifest.json> --out <output.tr> [--locales L1,L2,...] [--no-bindings] [--check] [--json]"
    );
}

fn parse_locales_arg(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn emit_diagnostics(diags: &[CatalogDiagnostic], json: bool) -> ExitCode {
    if json {
        let obj = JsonVal::Object(BTreeMap::from([
            ("ok".to_string(), JsonVal::Bool(false)),
            (
                "diagnostics".to_string(),
                JsonVal::Array(diags.iter().map(CatalogDiagnostic::to_json).collect()),
            ),
        ]));
        println!("{}", obj.to_pretty_string());
    } else {
        for d in diags {
            eprintln!("{}", d.display_line());
        }
    }
    ExitCode::FAILURE
}

fn cmd_i18n_check(args: &[String]) -> ExitCode {
    let mut manifest: Option<PathBuf> = None;
    let mut locales_filter: Option<Vec<String>> = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => json = true,
            "--locales" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: `--locales` requires a comma-separated locale list");
                    return ExitCode::FAILURE;
                }
                locales_filter = Some(parse_locales_arg(&args[i]));
            }
            flag if flag.starts_with('-') => {
                eprintln!("error: unknown option `{flag}` for `trout i18n check`");
                return ExitCode::FAILURE;
            }
            path => {
                manifest = Some(PathBuf::from(path));
            }
        }
        i += 1;
    }
    let Some(manifest_path) = manifest else {
        eprintln!("error: `trout i18n check` requires a manifest path");
        print_i18n_usage();
        return ExitCode::FAILURE;
    };

    match parse_and_validate_catalog(&manifest_path, locales_filter.as_deref()) {
        Ok(data) => {
            if json {
                let obj = JsonVal::Object(BTreeMap::from([
                    ("ok".to_string(), JsonVal::Bool(true)),
                    ("catalog_id".to_string(), JsonVal::Str(data.catalog_id)),
                    (
                        "source_locale".to_string(),
                        JsonVal::Str(data.source_locale),
                    ),
                    (
                        "locales".to_string(),
                        JsonVal::Array(
                            data.selected_locales
                                .into_iter()
                                .map(JsonVal::Str)
                                .collect(),
                        ),
                    ),
                    (
                        "message_count".to_string(),
                        JsonVal::Int(data.source_messages.len() as i128),
                    ),
                    ("diagnostics".to_string(), JsonVal::Array(Vec::new())),
                ]));
                println!("{}", obj.to_pretty_string());
            } else {
                println!(
                    "ok: catalog `{}` ({} messages, {} locales)",
                    data.catalog_id,
                    data.source_messages.len(),
                    data.selected_locales.len()
                );
            }
            ExitCode::SUCCESS
        }
        Err(diags) => emit_diagnostics(&diags, json),
    }
}

fn cmd_i18n_compile(args: &[String]) -> ExitCode {
    let mut manifest: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut locales_filter: Option<Vec<String>> = None;
    let mut emit_bindings = true;
    let mut check_only = false;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => json = true,
            "--check" => check_only = true,
            "--no-bindings" => emit_bindings = false,
            "--out" | "-o" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: `--out` requires an output file path");
                    return ExitCode::FAILURE;
                }
                out_path = Some(PathBuf::from(&args[i]));
            }
            "--locales" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: `--locales` requires a comma-separated locale list");
                    return ExitCode::FAILURE;
                }
                locales_filter = Some(parse_locales_arg(&args[i]));
            }
            flag if flag.starts_with('-') => {
                eprintln!("error: unknown option `{flag}` for `trout i18n compile`");
                return ExitCode::FAILURE;
            }
            path => {
                manifest = Some(PathBuf::from(path));
            }
        }
        i += 1;
    }
    let Some(manifest_path) = manifest else {
        eprintln!("error: `trout i18n compile` requires a manifest path");
        print_i18n_usage();
        return ExitCode::FAILURE;
    };
    let Some(output_path) = out_path else {
        eprintln!("error: `trout i18n compile` requires `--out <output.tr>`");
        print_i18n_usage();
        return ExitCode::FAILURE;
    };

    let data = match parse_and_validate_catalog(&manifest_path, locales_filter.as_deref()) {
        Ok(d) => d,
        Err(diags) => return emit_diagnostics(&diags, json),
    };

    let generated = match generate_trout_module(&data, emit_bindings) {
        Ok(s) => s,
        Err(msg) => {
            return emit_diagnostics(
                &[CatalogDiagnostic {
                    code: "I18N001",
                    file: manifest_path.display().to_string(),
                    message_id: None,
                    line: 1,
                    column: 1,
                    message: msg,
                }],
                json,
            );
        }
    };

    let hash = sha256_prefixed(generated.as_bytes());
    if check_only {
        let existing = fs::read_to_string(&output_path).unwrap_or_default();
        if existing != generated {
            return emit_diagnostics(
                &[CatalogDiagnostic {
                    code: "I18N001",
                    file: output_path.display().to_string(),
                    message_id: None,
                    line: 1,
                    column: 1,
                    message: format!(
                        "compiled catalog `{}` is out of date; re-run `trout i18n compile`",
                        output_path.display()
                    ),
                }],
                json,
            );
        }
    } else {
        if let Some(parent) = output_path.parent()
            && !parent.as_os_str().is_empty()
            && let Err(e) = fs::create_dir_all(parent)
        {
            eprintln!("error: failed to create output directory: {e}");
            return ExitCode::FAILURE;
        }
        if let Err(e) = fs::write(&output_path, &generated) {
            eprintln!("error: failed to write `{}`: {e}", output_path.display());
            return ExitCode::FAILURE;
        }
    }

    if json {
        let obj = JsonVal::Object(BTreeMap::from([
            ("ok".to_string(), JsonVal::Bool(true)),
            ("catalog_id".to_string(), JsonVal::Str(data.catalog_id)),
            (
                "source_locale".to_string(),
                JsonVal::Str(data.source_locale),
            ),
            (
                "locales".to_string(),
                JsonVal::Array(
                    data.selected_locales
                        .into_iter()
                        .map(JsonVal::Str)
                        .collect(),
                ),
            ),
            (
                "message_count".to_string(),
                JsonVal::Int(data.source_messages.len() as i128),
            ),
            (
                "output_file".to_string(),
                JsonVal::Str(output_path.display().to_string()),
            ),
            (
                "output_bytes".to_string(),
                JsonVal::Int(generated.len() as i128),
            ),
            ("sha256".to_string(), JsonVal::Str(hash)),
            ("diagnostics".to_string(), JsonVal::Array(Vec::new())),
        ]));
        println!("{}", obj.to_pretty_string());
    } else {
        println!(
            "compiled `{}` -> {} ({} bytes, {})",
            data.catalog_id,
            output_path.display(),
            generated.len(),
            hash
        );
    }
    ExitCode::SUCCESS
}
