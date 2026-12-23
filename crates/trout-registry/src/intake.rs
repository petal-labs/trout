//! Owner requests that live in a package's own repository and that `trout-index` intake
//! reads. `.trout/yanks.toml` lists the versions the owner wants yanked:
//!
//! ```toml
//! [[yanked]]
//! version = "0.1.0"
//! reason = "wrong results for empty input"
//! ```
//!
//! Entries are unique per version and written sorted by version (SemVer order).

use std::cmp::Ordering;

use trout_check::pkg::semver::SemVer;

use crate::error::{ErrorKind, RegistryError, Result};
use crate::name::validate_version;

/// Where the yank requests live, relative to the package root.
pub const YANKS_PATH: &str = ".trout/yanks.toml";

/// The longest yank reason accepted, in characters.
pub const MAX_REASON_CHARS: usize = 200;

/// One yank request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YankEntry {
    pub version: String,
    pub reason: String,
}

/// The parsed `.trout/yanks.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct YankFile {
    pub yanked: Vec<YankEntry>,
}

fn schema<T>(message: impl Into<String>) -> Result<T> {
    Err(RegistryError::new(ErrorKind::Schema, message))
}

/// U+2028/U+2029 (line and paragraph separators) and the bidirectional embedding,
/// override and isolate controls (U+202A–U+202E, U+2066–U+2069), which can make a
/// reason display differently from its bytes.
fn is_separator_or_bidi(c: char) -> bool {
    matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// A yank reason must be non-empty, one line, free of control, line-separator and
/// bidirectional-override characters, and at most [`MAX_REASON_CHARS`] characters.
pub fn validate_reason(reason: &str) -> Result<()> {
    if reason.trim().is_empty() {
        return schema("the yank reason is empty");
    }
    if reason
        .chars()
        .any(|c| c.is_control() || is_separator_or_bidi(c))
    {
        return schema(
            "the yank reason must be a single line without control, line-separator or \
             bidirectional-override characters",
        );
    }
    let len = reason.chars().count();
    if len > MAX_REASON_CHARS {
        return schema(format!(
            "the yank reason is {len} characters; the limit is {MAX_REASON_CHARS}"
        ));
    }
    Ok(())
}

fn semver_cmp(a: &str, b: &str) -> Ordering {
    match (SemVer::parse(a), SemVer::parse(b)) {
        (Ok(x), Ok(y)) => x.cmp(&y).then_with(|| a.cmp(b)),
        _ => a.cmp(b),
    }
}

/// Removes a `#` comment that is outside any string.
fn strip_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (i, c) in line.char_indices() {
        match quote {
            Some('"') if escaped => escaped = false,
            Some('"') if c == '\\' => escaped = true,
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '#' => return &line[..i],
            None => {}
        }
    }
    line
}

/// Parses a TOML basic (`"…"`) or literal (`'…'`) string that makes up the whole value.
fn parse_string(value: &str, line: usize) -> Result<String> {
    let bad = |what: &str| schema(format!("{YANKS_PATH}:{line}: {what}"));
    if let Some(body) = value.strip_prefix('\'') {
        return match body.strip_suffix('\'') {
            Some(inner) if !inner.contains('\'') => Ok(inner.to_string()),
            _ => bad("malformed literal string"),
        };
    }
    let Some(body) = value.strip_prefix('"') else {
        return bad("expected a string");
    };
    let mut out = String::new();
    let mut chars = body.chars();
    loop {
        let Some(c) = chars.next() else {
            return bad("unterminated string");
        };
        match c {
            '"' => break,
            '\\' => {
                let escaped = match chars.next() {
                    Some('"') => '"',
                    Some('\\') => '\\',
                    Some('b') => '\u{8}',
                    Some('t') => '\t',
                    Some('n') => '\n',
                    Some('f') => '\u{c}',
                    Some('r') => '\r',
                    Some(u @ ('u' | 'U')) => {
                        let width = if u == 'u' { 4 } else { 8 };
                        let hex: String = chars.by_ref().take(width).collect();
                        let code = (hex.len() == width
                            && hex.bytes().all(|b| b.is_ascii_hexdigit()))
                        .then(|| u32::from_str_radix(&hex, 16).ok())
                        .flatten()
                        .and_then(char::from_u32);
                        match code {
                            Some(ch) => ch,
                            None => return bad("invalid unicode escape"),
                        }
                    }
                    _ => return bad("invalid escape"),
                };
                out.push(escaped);
            }
            c => out.push(c),
        }
    }
    if !chars.as_str().is_empty() {
        return bad("unexpected text after the string");
    }
    Ok(out)
}

/// Writes `s` as a TOML basic string.
fn quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

impl YankFile {
    /// Parses `.trout/yanks.toml`. Only `[[yanked]]` tables with exactly `version` (canonical
    /// SemVer) and `reason` (see [`validate_reason`]) are accepted, one per version.
    pub fn parse(src: &str) -> Result<YankFile> {
        struct Partial {
            line: usize,
            version: Option<String>,
            reason: Option<String>,
        }
        fn finish(p: Partial, file: &mut YankFile) -> Result<()> {
            let (Some(version), Some(reason)) = (p.version, p.reason) else {
                return schema(format!(
                    "{YANKS_PATH}:{}: a [[yanked]] entry needs `version` and `reason`",
                    p.line
                ));
            };
            validate_version(&version)?;
            validate_reason(&reason)?;
            if file.yanked.iter().any(|e| e.version == version) {
                return schema(format!("{YANKS_PATH}: version {version} is listed twice"));
            }
            file.yanked.push(YankEntry { version, reason });
            Ok(())
        }

        let mut file = YankFile::default();
        let mut current: Option<Partial> = None;
        for (idx, raw) in src.lines().enumerate() {
            let line = idx + 1;
            let text = strip_comment(raw).trim();
            if text.is_empty() {
                continue;
            }
            if text.starts_with('[') {
                let header: String = text.chars().filter(|c| !c.is_whitespace()).collect();
                if header != "[[yanked]]" {
                    return schema(format!(
                        "{YANKS_PATH}:{line}: only [[yanked]] tables are allowed"
                    ));
                }
                if let Some(p) = current.take() {
                    finish(p, &mut file)?;
                }
                current = Some(Partial {
                    line,
                    version: None,
                    reason: None,
                });
                continue;
            }
            let Some(entry) = current.as_mut() else {
                return schema(format!(
                    "{YANKS_PATH}:{line}: keys must be inside a [[yanked]] table"
                ));
            };
            let Some((key, value)) = text.split_once('=') else {
                return schema(format!("{YANKS_PATH}:{line}: expected `key = value`"));
            };
            let value = parse_string(value.trim(), line)?;
            let slot = match key.trim() {
                "version" => &mut entry.version,
                "reason" => &mut entry.reason,
                other => {
                    return schema(format!("{YANKS_PATH}:{line}: unknown key `{other}`"));
                }
            };
            if slot.is_some() {
                return schema(format!(
                    "{YANKS_PATH}:{line}: `{}` is set twice",
                    key.trim()
                ));
            }
            *slot = Some(value);
        }
        if let Some(p) = current.take() {
            finish(p, &mut file)?;
        }
        file.yanked
            .sort_by(|a, b| semver_cmp(&a.version, &b.version));
        Ok(file)
    }

    /// The canonical file text: entries sorted by version, separated by a blank line.
    pub fn to_toml(&self) -> String {
        let mut entries: Vec<&YankEntry> = self.yanked.iter().collect();
        entries.sort_by(|a, b| semver_cmp(&a.version, &b.version));
        entries.dedup_by(|a, b| a.version == b.version);
        entries
            .iter()
            .map(|e| {
                format!(
                    "[[yanked]]\nversion = {}\nreason = {}\n",
                    quote(&e.version),
                    quote(&e.reason)
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Adds a yank request, replacing the reason if `version` is already listed. Returns
    /// whether the version was already listed.
    pub fn yank(&mut self, version: &str, reason: &str) -> Result<bool> {
        validate_version(version)?;
        validate_reason(reason)?;
        if let Some(e) = self.yanked.iter_mut().find(|e| e.version == version) {
            e.reason = reason.to_string();
            return Ok(true);
        }
        self.yanked.push(YankEntry {
            version: version.to_string(),
            reason: reason.to_string(),
        });
        self.yanked
            .sort_by(|a, b| semver_cmp(&a.version, &b.version));
        Ok(false)
    }

    /// Removes the yank request for `version`; fails if there is none.
    pub fn unyank(&mut self, version: &str) -> Result<()> {
        validate_version(version)?;
        let before = self.yanked.len();
        self.yanked.retain(|e| e.version != version);
        if self.yanked.len() == before {
            return Err(RegistryError::new(
                ErrorKind::NotFound,
                format!("{YANKS_PATH} does not yank version {version}"),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_sorts_by_semver_and_escapes() {
        let mut file = YankFile::default();
        assert!(!file.yank("0.10.0", "a \"quoted\" \\ reason").unwrap());
        assert!(!file.yank("0.9.0", "older").unwrap());
        assert!(!file.yank("0.9.0-rc.1", "pre").unwrap());
        let text = file.to_toml();
        assert_eq!(
            text,
            "[[yanked]]\nversion = \"0.9.0-rc.1\"\nreason = \"pre\"\n\n\
             [[yanked]]\nversion = \"0.9.0\"\nreason = \"older\"\n\n\
             [[yanked]]\nversion = \"0.10.0\"\nreason = \"a \\\"quoted\\\" \\\\ reason\"\n"
        );
        assert_eq!(YankFile::parse(&text).unwrap(), file);
        assert!(file.yank("0.9.0", "newer reason").unwrap());
        assert_eq!(file.yanked.len(), 3);
        file.unyank("0.9.0").unwrap();
        assert!(file.unyank("0.9.0").is_err());
        assert_eq!(YankFile::parse("").unwrap(), YankFile::default());
        assert_eq!(YankFile::default().to_toml(), "");
    }

    #[test]
    fn parse_accepts_comments_literals_and_unicode_escapes() {
        let file = YankFile::parse(
            "# owner requests\n\n[[ yanked ]]  # first\nreason = 'has # inside'\nversion = \"1.0.0\" # c\n\
             [[yanked]]\nversion = \"0.1.0\"\nreason = \"caf\\u00e9\"\n",
        )
        .unwrap();
        assert_eq!(
            file.yanked,
            vec![
                YankEntry {
                    version: "0.1.0".into(),
                    reason: "café".into()
                },
                YankEntry {
                    version: "1.0.0".into(),
                    reason: "has # inside".into()
                },
            ]
        );
    }

    #[test]
    fn parse_rejects_malformed_files() {
        for src in [
            "version = \"0.1.0\"\n",
            "[yanked]\nversion = \"0.1.0\"\nreason = \"r\"\n",
            "[[yanked]]\nversion = \"0.1.0\"\n",
            "[[yanked]]\nversion = \"v0.1.0\"\nreason = \"r\"\n",
            "[[yanked]]\nversion = \"0.1\"\nreason = \"r\"\n",
            "[[yanked]]\nversion = 1\nreason = \"r\"\n",
            "[[yanked]]\nversion = \"0.1.0\"\nreason = \"\"\n",
            "[[yanked]]\nversion = \"0.1.0\"\nreason = \"a\\nb\"\n",
            "[[yanked]]\nversion = \"0.1.0\"\nreason = \"r\"\nextra = \"x\"\n",
            "[[yanked]]\nversion = \"0.1.0\"\nversion = \"0.2.0\"\nreason = \"r\"\n",
            "[[yanked]]\nversion = \"0.1.0\"\nreason = \"r\" trailing\n",
            "[[yanked]]\nversion = \"0.1.0\"\nreason = \"unterminated\n",
            "[[yanked]]\nversion = \"0.1.0\"\nreason = \"r\"\n[[yanked]]\nversion = \"0.1.0\"\nreason = \"s\"\n",
        ] {
            assert!(YankFile::parse(src).is_err(), "accepted {src:?}");
        }
        let long = format!(
            "[[yanked]]\nversion = \"0.1.0\"\nreason = \"{}\"\n",
            "é".repeat(201)
        );
        assert!(YankFile::parse(&long).is_err());
        let max = format!(
            "[[yanked]]\nversion = \"0.1.0\"\nreason = \"{}\"\n",
            "é".repeat(200)
        );
        assert!(YankFile::parse(&max).is_ok());
        // `\u` takes exactly four ASCII hex digits; `from_str_radix` alone would accept `+`.
        assert!(
            YankFile::parse("[[yanked]]\nversion = \"0.1.0\"\nreason = \"\\u+0e9\"\n").is_err()
        );
        assert!(
            YankFile::parse("[[yanked]]\nversion = \"0.1.0\"\nreason = \"\\U+00000e9\"\n").is_err()
        );
    }

    #[test]
    fn reasons_reject_line_separators_and_bidi_controls() {
        for c in [
            '\u{2028}', '\u{2029}', '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}', '\u{202e}',
            '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
        ] {
            assert!(
                validate_reason(&format!("bad {c} reason")).is_err(),
                "{:x}",
                c as u32
            );
        }
        assert!(validate_reason("caf\u{e9} \u{2014} fine").is_ok());
    }
}
