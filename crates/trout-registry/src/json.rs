//! Strict JSON parser and canonical serializer.
//!
//! Canonical form: UTF-8, object keys sorted bytewise, no insignificant whitespace,
//! integers only, no duplicate keys, minimal string escaping. Signed registry documents
//! additionally end with a single `\n`.

use crate::error::{ErrorKind, Result, err};
use std::collections::BTreeMap;

/// The largest magnitude integer accepted (signed 64-bit range).
const INT_MIN: i128 = i64::MIN as i128;
const INT_MAX: i128 = u64::MAX as i128;
/// Maximum nesting depth accepted by the parser.
const MAX_DEPTH: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i128),
    Str(String),
    Array(Vec<Value>),
    Object(BTreeMap<String, Value>),
}

impl Value {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_object(&self) -> Option<&BTreeMap<String, Value>> {
        match self {
            Self::Object(m) => Some(m),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Value]> {
        match self {
            Self::Array(a) => Some(a),
            _ => None,
        }
    }

    pub fn as_int(&self) -> Option<i128> {
        match self {
            Self::Int(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// Serializes compactly in canonical form, without a trailing newline.
    pub fn to_canonical(&self) -> String {
        let mut out = String::new();
        self.write(&mut out);
        out
    }

    /// Serializes as a signed registry document: canonical form plus one trailing `\n`.
    pub fn to_document_bytes(&self) -> Vec<u8> {
        let mut s = self.to_canonical();
        s.push('\n');
        s.into_bytes()
    }

    fn write(&self, out: &mut String) {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Self::Int(n) => out.push_str(&n.to_string()),
            Self::Str(s) => write_string(out, s),
            Self::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.write(out);
                }
                out.push(']');
            }
            Self::Object(map) => {
                out.push('{');
                for (i, (k, v)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_string(out, k);
                    out.push(':');
                    v.write(out);
                }
                out.push('}');
            }
        }
    }
}

fn write_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Parses any strict JSON text (whitespace allowed). Rejects duplicate keys, floats,
/// exponents, leading zeros, lone surrogates and trailing data.
pub fn parse(bytes: &[u8]) -> Result<Value> {
    let text = match std::str::from_utf8(bytes) {
        Ok(t) => t,
        Err(_) => return err(ErrorKind::Json, "JSON is not valid UTF-8"),
    };
    let mut p = Parser {
        s: text.as_bytes(),
        i: 0,
    };
    p.ws();
    let v = p.value(0)?;
    p.ws();
    if p.i != p.s.len() {
        return p.fail("trailing data after JSON value");
    }
    Ok(v)
}

/// Parses a signed registry document and requires that its bytes are exactly the
/// canonical serialization of the parsed value followed by one `\n`.
pub fn parse_document(bytes: &[u8]) -> Result<Value> {
    let v = parse(bytes)?;
    if v.to_document_bytes() != bytes {
        return err(
            ErrorKind::Json,
            "document is not in canonical JSON form (sorted keys, no whitespace, one trailing newline)",
        );
    }
    Ok(v)
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
}

impl Parser<'_> {
    fn fail<T>(&self, msg: &str) -> Result<T> {
        err(ErrorKind::Json, format!("{msg} at byte {}", self.i))
    }

    fn ws(&mut self) {
        while self.i < self.s.len() && matches!(self.s[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn lit(&mut self, word: &str, v: Value) -> Result<Value> {
        if self.s[self.i..].starts_with(word.as_bytes()) {
            self.i += word.len();
            Ok(v)
        } else {
            self.fail("invalid literal")
        }
    }

    fn value(&mut self, depth: usize) -> Result<Value> {
        if depth > MAX_DEPTH {
            return self.fail("JSON nesting too deep");
        }
        match self.peek() {
            Some(b'n') => self.lit("null", Value::Null),
            Some(b't') => self.lit("true", Value::Bool(true)),
            Some(b'f') => self.lit("false", Value::Bool(false)),
            Some(b'"') => Ok(Value::Str(self.string()?)),
            Some(b'[') => self.array(depth),
            Some(b'{') => self.object(depth),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(_) => self.fail("unexpected character"),
            None => self.fail("unexpected end of JSON"),
        }
    }

    fn number(&mut self) -> Result<Value> {
        let start = self.i;
        if self.peek() == Some(b'-') {
            self.i += 1;
        }
        let digits_start = self.i;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.i += 1;
        }
        let digits = &self.s[digits_start..self.i];
        if digits.is_empty() {
            return self.fail("invalid number");
        }
        if digits.len() > 1 && digits[0] == b'0' {
            return self.fail("leading zeros are not allowed");
        }
        if matches!(self.peek(), Some(b'.' | b'e' | b'E')) {
            return self.fail("only integers are allowed");
        }
        let text = std::str::from_utf8(&self.s[start..self.i]).unwrap_or("");
        if text == "-0" {
            return self.fail("negative zero is not allowed");
        }
        match text.parse::<i128>() {
            Ok(n) if (INT_MIN..=INT_MAX).contains(&n) => Ok(Value::Int(n)),
            _ => self.fail("integer out of range"),
        }
    }

    fn hex4(&mut self) -> Result<u32> {
        if self.i + 4 > self.s.len() {
            return self.fail("truncated unicode escape");
        }
        let h = std::str::from_utf8(&self.s[self.i..self.i + 4]).unwrap_or("");
        match u32::from_str_radix(h, 16) {
            Ok(n) if h.bytes().all(|b| b.is_ascii_hexdigit()) => {
                self.i += 4;
                Ok(n)
            }
            _ => self.fail("invalid unicode escape"),
        }
    }

    fn string(&mut self) -> Result<String> {
        self.i += 1; // opening quote
        let mut out = String::new();
        loop {
            let Some(b) = self.peek() else {
                return self.fail("unterminated string");
            };
            match b {
                b'"' => {
                    self.i += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.i += 1;
                    let Some(e) = self.peek() else {
                        return self.fail("unterminated escape");
                    };
                    self.i += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hi = self.hex4()?;
                            let cp = if (0xD800..0xDC00).contains(&hi) {
                                if !self.s[self.i..].starts_with(b"\\u") {
                                    return self.fail("lone surrogate");
                                }
                                self.i += 2;
                                let lo = self.hex4()?;
                                if !(0xDC00..0xE000).contains(&lo) {
                                    return self.fail("invalid surrogate pair");
                                }
                                0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
                            } else if (0xDC00..0xE000).contains(&hi) {
                                return self.fail("lone surrogate");
                            } else {
                                hi
                            };
                            match char::from_u32(cp) {
                                Some(c) => out.push(c),
                                None => return self.fail("invalid code point"),
                            }
                        }
                        _ => return self.fail("invalid escape"),
                    }
                }
                0x00..=0x1f => return self.fail("unescaped control character in string"),
                _ => {
                    // Copy one UTF-8 scalar (input already validated as UTF-8).
                    let len = utf8_len(b);
                    let chunk = &self.s[self.i..self.i + len];
                    out.push_str(std::str::from_utf8(chunk).unwrap_or("\u{fffd}"));
                    self.i += len;
                }
            }
        }
    }

    fn array(&mut self, depth: usize) -> Result<Value> {
        self.i += 1;
        let mut items = Vec::new();
        self.ws();
        if self.peek() == Some(b']') {
            self.i += 1;
            return Ok(Value::Array(items));
        }
        loop {
            self.ws();
            items.push(self.value(depth + 1)?);
            self.ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    return Ok(Value::Array(items));
                }
                _ => return self.fail("expected `,` or `]`"),
            }
        }
    }

    fn object(&mut self, depth: usize) -> Result<Value> {
        self.i += 1;
        let mut map = BTreeMap::new();
        self.ws();
        if self.peek() == Some(b'}') {
            self.i += 1;
            return Ok(Value::Object(map));
        }
        loop {
            self.ws();
            if self.peek() != Some(b'"') {
                return self.fail("expected object key");
            }
            let key = self.string()?;
            self.ws();
            if self.peek() != Some(b':') {
                return self.fail("expected `:`");
            }
            self.i += 1;
            self.ws();
            let v = self.value(depth + 1)?;
            if map.insert(key.clone(), v).is_some() {
                return self.fail(&format!("duplicate key `{key}`"));
            }
            self.ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    return Ok(Value::Object(map));
                }
                _ => return self.fail("expected `,` or `}`"),
            }
        }
    }
}

fn utf8_len(first: u8) -> usize {
    match first {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        _ => 4,
    }
}

/// Builder helpers for constructing objects in code.
pub fn obj<const N: usize>(fields: [(&str, Value); N]) -> Value {
    Value::Object(
        fields
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    )
}

pub fn s(v: impl Into<String>) -> Value {
    Value::Str(v.into())
}

pub fn int(v: impl Into<i128>) -> Value {
    Value::Int(v.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_canonical() {
        let src = br#"{"a":[1,-2,true,false,null],"b":{"c":"x\"y\\z\n\u0001"},"z":""}"#;
        let v = parse(src).unwrap();
        assert_eq!(v.to_canonical().as_bytes(), src);
        let mut doc = src.to_vec();
        doc.push(b'\n');
        assert_eq!(parse_document(&doc).unwrap(), v);
    }

    #[test]
    fn rejects_non_canonical_documents() {
        assert!(parse_document(b"{\"b\":1,\"a\":2}\n").is_err()); // unsorted
        assert!(parse_document(b"{\"a\": 1}\n").is_err()); // whitespace
        assert!(parse_document(b"{\"a\":1}").is_err()); // no newline
        assert!(parse_document(b"{\"a\":1}\n\n").is_err()); // extra newline
        assert!(parse_document(b"{\"a\":\"\\/\"}\n").is_err()); // needless escape
        assert!(parse_document(b"{\"a\":\"\\u0041\"}\n").is_err());
        assert!(parse_document(b"{\"a\":1}\n").is_ok());
    }

    #[test]
    fn rejects_invalid_json() {
        for bad in [
            &b"{\"a\":1,\"a\":2}"[..],
            b"1.5",
            b"1e3",
            b"01",
            b"-0",
            b"-",
            b"\"\\ud800\"",
            b"\"\\udc00\"",
            b"\"\\ud800\\u0041\"",
            b"\"\\x\"",
            b"\"\x01\"",
            b"\"abc",
            b"[1,]",
            b"{\"a\" 1}",
            b"{1:2}",
            b"{\"a\":1",
            b"tru",
            b"nul",
            b"[1] x",
            b"",
            b"@",
            b"\"\\u12\"",
            b"\"\\uzzzz\"",
            b"99999999999999999999999",
            b"\xff",
        ] {
            assert!(
                parse(bad).is_err(),
                "accepted {:?}",
                String::from_utf8_lossy(bad)
            );
        }
        let deep = "[".repeat(100) + &"]".repeat(100);
        assert!(parse(deep.as_bytes()).is_err());
    }

    #[test]
    fn parses_escapes_and_unicode() {
        let v = parse("\"\\u00e9\\ud83d\\ude00/\\b\\f\\r\\t\\/é\"".as_bytes()).unwrap();
        assert_eq!(v.as_str().unwrap(), "é😀/\u{8}\u{c}\r\t/é");
        assert_eq!(
            Value::Str("\u{8}\u{c}\r\t\u{1f}".into()).to_canonical(),
            "\"\\b\\f\\r\\t\\u001f\""
        );
        let v = parse(b" { \"k\" : [ ] , \"m\" : { } } ").unwrap();
        assert_eq!(v.to_canonical(), "{\"k\":[],\"m\":{}}");
    }

    #[test]
    fn accessors_and_builders() {
        let v = obj([("a", int(1)), ("b", s("x")), ("c", Value::Bool(true))]);
        let m = v.as_object().unwrap();
        assert_eq!(m["a"].as_int(), Some(1));
        assert_eq!(m["b"].as_str(), Some("x"));
        assert_eq!(m["c"].as_bool(), Some(true));
        assert!(m["a"].as_str().is_none());
        assert!(m["b"].as_int().is_none());
        assert!(m["b"].as_bool().is_none());
        assert!(m["b"].as_array().is_none());
        assert!(m["b"].as_object().is_none());
        assert_eq!(Value::Array(vec![]).as_array().unwrap().len(), 0);
        assert_eq!(
            parse(b"18446744073709551615").unwrap(),
            Value::Int(u64::MAX as i128)
        );
        assert_eq!(
            parse(b"-9223372036854775808").unwrap(),
            Value::Int(i64::MIN as i128)
        );
    }
}
