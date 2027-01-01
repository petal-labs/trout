//! Byte spans and source line/column mapping for Trout diagnostics.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

impl Span {
    pub const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    pub const fn merge(self, other: Self) -> Self {
        let start = if self.start < other.start {
            self.start
        } else {
            other.start
        };
        let end = if self.end > other.end {
            self.end
        } else {
            other.end
        };
        Self { start, end }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineCol {
    pub line: usize,
    pub col: usize,
}

#[derive(Debug, Clone)]
pub struct SourceFileMap {
    pub path: String,
    line_starts: Vec<usize>,
    len: usize,
}

impl SourceFileMap {
    pub fn new(path: impl Into<String>, src: &str) -> Self {
        let mut line_starts = vec![0];
        for (idx, b) in src.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push(idx + 1);
            }
        }
        Self {
            path: path.into(),
            line_starts,
            len: src.len(),
        }
    }

    pub fn line_col(&self, offset: usize) -> LineCol {
        let clamped = offset.min(self.len);
        let line_idx = match self.line_starts.binary_search(&clamped) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        LineCol {
            line: line_idx + 1,
            col: clamped.saturating_sub(self.line_starts[line_idx]) + 1,
        }
    }
}

/// `path:line:col` of the start of `span` in `src`.
pub fn location(path: impl std::fmt::Display, src: &str, span: Span) -> String {
    let at = SourceFileMap::new("", src).line_col(span.start);
    format!("{path}:{}:{}", at.line, at.col)
}
