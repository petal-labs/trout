//! The compiler, CLI and MCP use byte columns. Only LSP uses UTF-16 code units.
use trout_syntax::{LineCol, SourceFileMap};

/// Map byte spans to one-based line and UTF-16 column pairs for the editor.
/// The caller subtracts one on the wire. Keep the common ASCII path O(log lines).
pub(crate) struct EditorMap<'a> {
    map: SourceFileMap,
    source: &'a str,
    ascii: bool,
}

impl<'a> EditorMap<'a> {
    pub(crate) fn new(path: &str, source: &'a str) -> Self {
        Self {
            map: SourceFileMap::new(path, source),
            source,
            ascii: source.is_ascii(),
        }
    }

    pub(crate) fn line_col(&self, offset: usize) -> LineCol {
        let mut end = self.source.floor_char_boundary(offset);
        let bytes = self.source.as_bytes();
        if bytes.get(end) == Some(&b'\n') && end > 0 && bytes[end - 1] == b'\r' {
            end -= 1;
        }
        let mut lc = self.map.line_col(end);
        if !self.ascii {
            lc.col = 1 + self.source[end - (lc.col - 1)..end].encode_utf16().count();
        }
        lc
    }
}

/// Clamp past-EOL positions and snap a split surrogate to the start of its scalar.
pub(crate) fn byte_column(line: &str, mut units: usize) -> usize {
    for (byte, c) in line.char_indices() {
        if units < c.len_utf16() {
            return byte;
        }
        units -= c.len_utf16();
    }
    line.len()
}

pub(crate) fn lsp_pos_to_offset(source: &str, line: usize, column: usize) -> usize {
    let start = if line == 0 {
        0
    } else if let Some((i, _)) = source.match_indices('\n').nth(line - 1) {
        i + 1
    } else {
        return source.len();
    };
    let text = source[start..].lines().next().unwrap_or("");
    start + byte_column(text, column)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_use_utf16_even_on_crlf_and_split_surrogates() {
        for newline in ["\n", "\r\n"] {
            let source = format!("雪🐟x{newline}🐟éz{newline}");
            let map = EditorMap::new("", &source);
            for (line, col, byte) in [
                (0, 0, 0),
                (0, 1, 3),
                (0, 3, 7),
                (0, 4, 8),
                (1, 2, source.find('é').unwrap()),
                (1, 3, source.find('z').unwrap()),
                (2, 0, source.len()),
            ] {
                assert_eq!(lsp_pos_to_offset(&source, line, col), byte);
                assert_eq!(
                    map.line_col(byte),
                    LineCol {
                        line: line + 1,
                        col: col + 1
                    }
                );
            }
            assert_eq!(lsp_pos_to_offset(&source, 0, 2), 3);
            assert_eq!(lsp_pos_to_offset(&source, 0, 500), 8);
            assert_eq!(map.line_col(source.find('\n').unwrap()).col, 5);
        }
    }
}
