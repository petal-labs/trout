//! Zero-dependency JSON parser and stdio JSON-RPC 2.0 framing for `trout-lsp` and `trout-mcp`.

use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use trout_core::JsonVal;

/// Parses a JSON document into `trout_core::JsonVal`.
pub fn parse_json(src: &str) -> Result<JsonVal, String> {
    let mut p = JsonParser {
        bytes: src.as_bytes(),
        src,
        pos: 0,
    };
    let val = p.parse_val()?;
    p.skip_ws();
    if p.pos != p.bytes.len() {
        return Err(format!("trailing bytes at offset {}", p.pos));
    }
    Ok(val)
}

/// Serializes `JsonVal` compactly on a single line (ideal for JSON-RPC framing).
pub fn to_compact_json(val: &JsonVal) -> String {
    let mut out = String::new();
    write_compact(val, &mut out);
    out
}

fn write_compact(val: &JsonVal, out: &mut String) {
    match val {
        JsonVal::Null => out.push_str("null"),
        JsonVal::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        JsonVal::Int(n) => out.push_str(&n.to_string()),
        JsonVal::Str(s) => trout_core::json::write_escaped(out, s),
        JsonVal::Array(arr) => {
            out.push('[');
            for (i, it) in arr.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_compact(it, out);
            }
            out.push(']');
        }
        JsonVal::Object(map) => {
            out.push('{');
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                trout_core::json::write_escaped(out, k);
                out.push(':');
                write_compact(v, out);
            }
            out.push('}');
        }
    }
}

/// Reads one `Content-Length: N\r\n\r\n<body>` LSP message from `reader`.
pub fn read_lsp_message(reader: &mut impl BufRead) -> Result<Option<JsonVal>, String> {
    let mut content_len: Option<usize> = None;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).map_err(|e| e.to_string())?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((key, rest)) = trimmed.split_once(':')
            && key.eq_ignore_ascii_case("Content-Length")
        {
            if content_len.is_some() {
                return Err("duplicate Content-Length header".into());
            }
            content_len = Some(
                rest.trim()
                    .parse::<usize>()
                    .map_err(|e| format!("invalid Content-Length: {e}"))?,
            );
        }
    }
    let len = content_len.ok_or_else(|| "missing Content-Length header".to_string())?;
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).map_err(|e| e.to_string())?;
    let body = String::from_utf8(buf).map_err(|e| e.to_string())?;
    parse_json(&body).map(Some)
}

/// Writes one `Content-Length: N\r\n\r\n<body>` LSP message to `writer`.
pub fn write_lsp_message(writer: &mut impl Write, val: &JsonVal) -> Result<(), String> {
    let body = to_compact_json(val);
    write!(writer, "Content-Length: {}\r\n\r\n{}", body.len(), body).map_err(|e| e.to_string())?;
    writer.flush().map_err(|e| e.to_string())
}

/// Reads one newline-delimited JSON-RPC 2.0 MCP message from `reader`.
pub fn read_mcp_message(reader: &mut impl BufRead) -> Result<Option<JsonVal>, String> {
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).map_err(|e| e.to_string())?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        return parse_json(trimmed).map(Some);
    }
}

/// Writes one newline-delimited JSON-RPC 2.0 MCP message to `writer`.
pub fn write_mcp_message(writer: &mut impl Write, val: &JsonVal) -> Result<(), String> {
    let body = to_compact_json(val);
    writeln!(writer, "{body}").map_err(|e| e.to_string())?;
    writer.flush().map_err(|e| e.to_string())
}

pub fn json_obj_get<'a>(val: &'a JsonVal, key: &str) -> Option<&'a JsonVal> {
    match val {
        JsonVal::Object(m) => m.get(key),
        _ => None,
    }
}

pub fn json_str(val: &JsonVal) -> Option<&str> {
    match val {
        JsonVal::Str(s) => Some(s.as_str()),
        _ => None,
    }
}

pub fn json_int(val: &JsonVal) -> Option<i128> {
    match val {
        JsonVal::Int(n) => Some(*n),
        _ => None,
    }
}

pub fn json_bool(val: &JsonVal) -> Option<bool> {
    match val {
        JsonVal::Bool(b) => Some(*b),
        _ => None,
    }
}

pub fn rpc_result(id: JsonVal, result: JsonVal) -> JsonVal {
    let mut o = BTreeMap::new();
    o.insert("jsonrpc".into(), JsonVal::Str("2.0".into()));
    o.insert("id".into(), id);
    o.insert("result".into(), result);
    JsonVal::Object(o)
}

pub fn rpc_notification(method: &str, params: JsonVal) -> JsonVal {
    let mut o = BTreeMap::new();
    o.insert("jsonrpc".into(), JsonVal::Str("2.0".into()));
    o.insert("method".into(), JsonVal::Str(method.into()));
    o.insert("params".into(), params);
    JsonVal::Object(o)
}

pub fn rpc_error(id: JsonVal, code: i128, message: impl Into<String>) -> JsonVal {
    let mut err = BTreeMap::new();
    err.insert("code".into(), JsonVal::Int(code));
    err.insert("message".into(), JsonVal::Str(message.into()));
    let mut o = BTreeMap::new();
    o.insert("jsonrpc".into(), JsonVal::Str("2.0".into()));
    o.insert("id".into(), id);
    o.insert("error".into(), JsonVal::Object(err));
    JsonVal::Object(o)
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    src: &'a str,
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_val(&mut self) -> Result<JsonVal, String> {
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.parse_object(),
            Some(b'[') => self.parse_array(),
            Some(b'"') => self.parse_string().map(JsonVal::Str),
            Some(b't') => {
                self.expect_bytes(b"true")?;
                Ok(JsonVal::Bool(true))
            }
            Some(b'f') => {
                self.expect_bytes(b"false")?;
                Ok(JsonVal::Bool(false))
            }
            Some(b'n') => {
                self.expect_bytes(b"null")?;
                Ok(JsonVal::Null)
            }
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            other => Err(format!("unexpected JSON byte {other:?} at {}", self.pos)),
        }
    }

    fn expect_bytes(&mut self, expected: &[u8]) -> Result<(), String> {
        if self.bytes[self.pos..].starts_with(expected) {
            self.pos += expected.len();
            Ok(())
        } else {
            Err(format!("expected {:?} at {}", expected, self.pos))
        }
    }

    /// Four hex digits of a `\u` escape, as a UTF-16 code unit.
    fn hex4(&mut self) -> Result<u32, String> {
        let hex = self
            .src
            .get(self.pos..self.pos + 4)
            .ok_or("truncated unicode escape")?;
        let unit = u32::from_str_radix(hex, 16).map_err(|e| e.to_string())?;
        self.pos += 4;
        Ok(unit)
    }

    fn parse_string(&mut self) -> Result<String, String> {
        if self.peek() != Some(b'"') {
            return Err(format!("expected `\"` at {}", self.pos));
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Ok(out);
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = *self
                    .bytes
                    .get(self.pos)
                    .ok_or_else(|| "unterminated escape".to_string())?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'u' => {
                        if self.pos + 4 > self.bytes.len() {
                            return Err("truncated unicode escape".into());
                        }
                        let unit = self.hex4()?;
                        let ch = if (0xd800..0xdc00).contains(&unit) {
                            // A high surrogate must be followed by `\u` and a low surrogate.
                            if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                return Err("unpaired surrogate in unicode escape".into());
                            }
                            self.pos += 2;
                            let low = self.hex4()?;
                            if !(0xdc00..0xe000).contains(&low) {
                                return Err("unpaired surrogate in unicode escape".into());
                            }
                            char::from_u32(0x10000 + ((unit - 0xd800) << 10) + (low - 0xdc00))
                        } else {
                            char::from_u32(unit)
                        };
                        out.push(ch.ok_or("unpaired surrogate in unicode escape")?);
                    }
                    other => return Err(format!("invalid escape `\\{}`", other as char)),
                }
            } else {
                let ch = self.src[self.pos..].chars().next().unwrap();
                out.push(ch);
                self.pos += ch.len_utf8();
            }
        }
        Err("unterminated JSON string".into())
    }

    fn parse_number(&mut self) -> Result<JsonVal, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        while self.pos < self.bytes.len()
            && matches!(
                self.bytes[self.pos],
                b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-'
            )
        {
            self.pos += 1;
        }
        let s = &self.src[start..self.pos];
        if let Ok(n) = s.parse::<i128>() {
            Ok(JsonVal::Int(n))
        } else {
            Ok(JsonVal::Str(s.to_string()))
        }
    }

    fn parse_array(&mut self) -> Result<JsonVal, String> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonVal::Array(items));
        }
        loop {
            items.push(self.parse_val()?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonVal::Array(items));
                }
                other => return Err(format!("expected `,` or `]` in array, got {other:?}")),
            }
        }
    }

    fn parse_object(&mut self) -> Result<JsonVal, String> {
        self.pos += 1; // '{'
        let mut map = BTreeMap::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonVal::Object(map));
        }
        loop {
            self.skip_ws();
            let k = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(format!("expected `:` after object key `{k}`"));
            }
            self.pos += 1;
            let v = self.parse_val()?;
            map.insert(k, v);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonVal::Object(map));
                }
                other => return Err(format!("expected `,` or `}}` in object, got {other:?}")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths_count_utf8_bytes_and_duplicate_headers_are_ambiguous() {
        let body = r#""🐟""#;
        let frame = format!("CONTENT-LENGTH: {}\r\n\r\n{body}", body.len());
        assert_eq!(
            super::read_lsp_message(&mut frame.as_bytes()).unwrap(),
            Some(super::JsonVal::Str("🐟".into()))
        );
        let duplicate = format!("Content-Length: 1\r\n{frame}");
        assert!(super::read_lsp_message(&mut duplicate.as_bytes()).is_err());
    }

    #[test]
    fn unicode_escapes_decode_surrogate_pairs_and_refuse_unpaired_ones() {
        let v = parse_json(r#""a\u00e9\ud834\udd73\udb40\udc41z""#).unwrap();
        assert_eq!(json_str(&v), Some("a\u{e9}\u{1d173}\u{e0041}z"));
        for bad in [
            r#""\ud834""#,
            r#""\ud834x""#,
            r#""\ud834\u0041""#,
            r#""\udd73""#,
        ] {
            assert!(parse_json(bad).is_err(), "{bad}");
        }
    }
}
