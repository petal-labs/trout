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
//!
//! It also holds the name registrations (`registrations/<name>.json`, pending claims) and
//! the release admission checks that `trout-index` runs before any feed change: a release
//! is admitted only if its record, tag and archive agree, its Sigstore bundle verifies and
//! its signer is authorized by a root override, the index-signed owners, or, for a first
//! release, the pending claim.

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use trout_check::manifest::{DependencySource, TroutManifest};
use trout_check::pkg::semver::SemVer;
use trout_kernel::sha256_hex;

use crate::encoding::{UnixTime, format_time};
use crate::error::{ErrorKind, RegistryError, Result, err};
use crate::json::{Value, int, parse_document, s};
use crate::model::{Authorization, IdentityKind, IndexDoc, ReleaseRecord, RootDoc};
use crate::name::{BUILTIN_RESERVED, PackageName, confusable_skeleton, validate_version};
use crate::root::{check_authorized, check_fresh, root_path, verify_anchor, verify_successor};
use crate::sig::{SigFile, verify_threshold};
use crate::sigstore::{SigstoreEvidence, verify_bundle};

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

/// Whether `c` must not reach a terminal or log raw: control characters (C0, DEL and C1,
/// which include line breaks and ANSI escapes), the Unicode line and paragraph separators
/// (U+2028, U+2029), and the bidirectional marks (U+200E, U+200F, U+061C), embeddings and
/// overrides (U+202A–U+202E) and isolates (U+2066–U+2069), which can make text display
/// differently from its bytes, and every other format character (general category Cf,
/// such as zero-width characters, U+FEFF and tag characters), which renders invisibly.
/// Yank reasons may not contain them, and the CLI escapes them before printing untrusted
/// text.
pub fn is_display_unsafe(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') || is_format_char(c)
}

/// Whether `c` has Unicode general category Cf (format), as of Unicode 15.1.
fn is_format_char(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{600}'..='\u{605}'
            | '\u{61c}'
            | '\u{6dd}'
            | '\u{70f}'
            | '\u{890}'..='\u{891}'
            | '\u{8e2}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206f}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{110bd}'
            | '\u{110cd}'
            | '\u{13430}'..='\u{1343f}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0001}'
            | '\u{e0020}'..='\u{e007f}'
    )
}

/// A yank reason must be non-empty, one line, free of every [`is_display_unsafe`]
/// character, and at most [`MAX_REASON_CHARS`] characters.
pub fn validate_reason(reason: &str) -> Result<()> {
    if reason.trim().is_empty() {
        return schema("the yank reason is empty");
    }
    if reason.chars().any(is_display_unsafe) {
        return schema(
            "the yank reason must be a single line without control, line-separator or \
             bidirectional characters",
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

// ---------------------------------------------------------------------------
// Name registrations
// ---------------------------------------------------------------------------

/// The OIDC issuer of GitHub Actions tokens; every registration's owner uses it.
pub const GITHUB_ISSUER: &str = "https://token.actions.githubusercontent.com";

/// The workflow file a registration names unless the author picks another.
pub const DEFAULT_WORKFLOW: &str = ".github/workflows/publish.yml";

/// The identity pattern of releases signed by `workflow` in `repository` on any `v*` tag:
/// `https://github.com/<repository>/<workflow>@refs/tags/v*`.
pub fn workflow_identity(repository: &str, workflow: &str) -> String {
    format!("https://github.com/{repository}/{workflow}@refs/tags/v*")
}

/// Document type of a registration file.
pub const TYPE_REGISTRATION: &str = "trout.registration.v1";

/// A pending claim expires this many seconds after `registered_at` (30 days) unless a
/// release has been admitted for the name by then.
pub const CLAIM_LIFETIME: UnixTime = 30 * 86_400;

const REGISTRATION_FIELDS: &[&str] = &[
    "format",
    "name",
    "registered_at",
    "repository",
    "type",
    "workflow",
];

/// A pending claim on a package name, stored as canonical JSON in
/// `registrations/<name>.json`. It becomes ownership when the first release signed by the
/// repository's workflow is admitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    pub name: String,
    /// `<owner>/<repo>` on GitHub, spelled exactly as Fulcio puts it in the certificate.
    pub repository: String,
    /// The workflow path in the repository, such as `.github/workflows/publish.yml`.
    pub workflow: String,
    pub registered_at: UnixTime,
}

fn is_owner_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-'
}

fn is_repo_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')
}

/// Checks `<owner>/<repo>`: `^[A-Za-z0-9-]+/[A-Za-z0-9._-]+$`, and the repository is not
/// `.` or `..`.
pub fn validate_repository(repository: &str) -> Result<()> {
    let ok = repository.split_once('/').is_some_and(|(owner, repo)| {
        !owner.is_empty()
            && owner.chars().all(is_owner_char)
            && !repo.is_empty()
            && repo.chars().all(is_repo_char)
            && repo != "."
            && repo != ".."
    });
    if ok {
        Ok(())
    } else {
        schema(format!(
            "invalid repository `{repository}` (expected `<owner>/<repo>` on GitHub)"
        ))
    }
}

/// Checks a workflow path: `.github/workflows/<file>.yml` or `.yaml`, where the file name
/// uses only ASCII letters, digits, `.`, `_` and `-` and does not start with `.`.
pub fn validate_workflow(workflow: &str) -> Result<()> {
    let ok = workflow
        .strip_prefix(".github/workflows/")
        .is_some_and(|file| {
            !file.starts_with('.')
                && file.chars().all(is_repo_char)
                && (file.ends_with(".yml") || file.ends_with(".yaml"))
        });
    if ok {
        Ok(())
    } else {
        schema(format!(
            "invalid workflow `{workflow}` (expected `.github/workflows/<file>.yml`)"
        ))
    }
}

impl Registration {
    /// Checks the name syntax (`Name`), the repository and the workflow path (`Schema`).
    pub fn validate(&self) -> Result<()> {
        PackageName::parse(&self.name)?;
        validate_repository(&self.repository)?;
        validate_workflow(&self.workflow)
    }

    /// The authorization this claim grants: the repository's workflow on any `v*` tag,
    /// certified by GitHub Actions, from the time of registration.
    pub fn owner(&self) -> Authorization {
        Authorization {
            kind: IdentityKind::Uri,
            identity: workflow_identity(&self.repository, &self.workflow),
            issuer: GITHUB_ISSUER.to_string(),
            not_before: self.registered_at,
            not_after: None,
        }
    }

    /// Whether the claim is older than [`CLAIM_LIFETIME`] at `now`.
    pub fn is_expired(&self, now: UnixTime) -> bool {
        now - self.registered_at >= CLAIM_LIFETIME
    }

    /// The file name of this claim in the registrations directory.
    pub fn file_name(&self) -> String {
        format!("{}.json", self.name)
    }

    /// Canonical JSON with one trailing newline.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut m = std::collections::BTreeMap::new();
        m.insert("type".to_string(), s(TYPE_REGISTRATION));
        m.insert("format".to_string(), int(1));
        m.insert("name".to_string(), s(self.name.as_str()));
        m.insert("repository".to_string(), s(self.repository.as_str()));
        m.insert("workflow".to_string(), s(self.workflow.as_str()));
        m.insert(
            "registered_at".to_string(),
            s(format_time(self.registered_at)),
        );
        Value::Object(m).to_document_bytes()
    }

    /// Parses a registration file. The bytes must be canonical, and every field must be
    /// present and known.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let v = parse_document(bytes)?;
        let Some(map) = v.as_object() else {
            return schema("registration: expected a JSON object");
        };
        if let Some(unknown) = map
            .keys()
            .find(|k| !REGISTRATION_FIELDS.contains(&k.as_str()))
        {
            return schema(format!("registration: unknown field `{unknown}`"));
        }
        let text = |key: &str| -> Result<&str> {
            match map.get(key).and_then(Value::as_str) {
                Some(v) => Ok(v),
                None => schema(format!(
                    "registration: missing or invalid field `{key}` (expected string)"
                )),
            }
        };
        let ty = text("type")?;
        if ty != TYPE_REGISTRATION {
            return err(
                ErrorKind::Substitution,
                format!("expected document type `{TYPE_REGISTRATION}`, found `{ty}`"),
            );
        }
        match map.get("format").and_then(Value::as_int) {
            Some(1) => {}
            Some(n) => {
                return err(
                    ErrorKind::Unsupported,
                    format!("registration: unsupported format {n}"),
                );
            }
            None => return schema("registration: missing or invalid field `format`"),
        }
        let reg = Self {
            name: text("name")?.to_string(),
            repository: text("repository")?.to_string(),
            workflow: text("workflow")?.to_string(),
            registered_at: crate::encoding::parse_time(text("registered_at")?)?,
        };
        reg.validate()?;
        Ok(reg)
    }
}

/// Reads `<registrations>/<name>.json`, if present. The name inside must match.
pub fn load_registration(registrations: &Path, name: &str) -> Result<Option<Registration>> {
    PackageName::parse(name)?;
    let path = registrations.join(format!("{name}.json"));
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => {
            return schema(format!(
                "`{}` is not a regular file (symlinks are refused)",
                path.display()
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return err(
                ErrorKind::Transport,
                format!("cannot inspect `{}`: {e}", path.display()),
            );
        }
    }
    let bytes = fs::read(&path).or_else(|e| {
        err(
            ErrorKind::Transport,
            format!("cannot read `{}`: {e}", path.display()),
        )
    })?;
    let reg = Registration::parse(&bytes)
        .map_err(|e| RegistryError::new(e.kind, format!("{}: {}", path.display(), e.message)))?;
    if reg.name != name {
        return schema(format!(
            "`{}` claims the name `{}`",
            path.display(),
            reg.name
        ));
    }
    Ok(Some(reg))
}

/// Every claim in the registrations directory (each `*.json` file; other files such as
/// `.gitkeep` are ignored). A missing directory holds no claims.
pub fn load_registrations(registrations: &Path) -> Result<Vec<Registration>> {
    let listing = match fs::read_dir(registrations) {
        Ok(l) => l,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return err(
                ErrorKind::Transport,
                format!("cannot read `{}`: {e}", registrations.display()),
            );
        }
    };
    let mut names = Vec::new();
    for entry in listing {
        let entry = entry.or_else(|e| {
            err(
                ErrorKind::Transport,
                format!("cannot read `{}`: {e}", registrations.display()),
            )
        })?;
        let file = entry.file_name();
        let Some(stem) = file.to_str().and_then(|f| f.strip_suffix(".json")) else {
            continue;
        };
        names.push(stem.to_string());
    }
    names.sort();
    let mut out = Vec::new();
    for name in names {
        match load_registration(registrations, &name)? {
            Some(reg) => out.push(reg),
            None => {
                return err(
                    ErrorKind::Transport,
                    format!("`{name}.json` disappeared while reading claims"),
                );
            }
        }
    }
    Ok(out)
}

/// The names that have a version list in the feed (`<feed>/index/**/<name>.json`).
pub fn listed_names(feed: &Path) -> Result<BTreeSet<String>> {
    fn walk(dir: &Path, feed: &Path, out: &mut BTreeSet<String>) -> Result<()> {
        let listing = match fs::read_dir(dir) {
            Ok(l) => l,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                return err(
                    ErrorKind::Transport,
                    format!("cannot read `{}`: {e}", dir.display()),
                );
            }
        };
        for entry in listing {
            let entry = entry.or_else(|e| {
                err(
                    ErrorKind::Transport,
                    format!("cannot read `{}`: {e}", dir.display()),
                )
            })?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).or_else(|e| {
                err(
                    ErrorKind::Transport,
                    format!("cannot inspect `{}`: {e}", path.display()),
                )
            })?;
            if meta.file_type().is_symlink() {
                return schema(format!(
                    "`{}` is a symlink; the feed holds only regular files",
                    path.display()
                ));
            }
            if meta.is_dir() {
                walk(&path, feed, out)?;
                continue;
            }
            let file = entry.file_name();
            let Some(stem) = file.to_str().and_then(|f| f.strip_suffix(".json")) else {
                continue;
            };
            let name = PackageName::parse(stem)?;
            let expected = feed.join(name.index_path());
            if path != expected {
                return schema(format!(
                    "`{}` is not where the version list of `{name}` belongs",
                    path.display()
                ));
            }
            out.insert(name.as_str().to_string());
        }
        Ok(())
    }
    let mut out = BTreeSet::new();
    walk(&feed.join("index"), feed, &mut out)?;
    Ok(out)
}

fn is_reserved(root: &RootDoc, name: &str) -> bool {
    BUILTIN_RESERVED.contains(&name) || root.reserved.iter().any(|r| r == name)
}

/// Checks a new claim: name syntax, not reserved (built in or by the root), not taken
/// (listed in the feed or overridden by the root), no pending claim, no confusable
/// skeleton shared with a listed, pending, overridden or reserved name, a valid
/// repository and workflow, and a `registered_at` not after `now`.
pub fn register_check(
    feed: &Path,
    registrations: &Path,
    root: &RootDoc,
    req: &Registration,
    now: UnixTime,
) -> Result<()> {
    req.validate()?;
    if req.registered_at > now {
        return schema(format!(
            "registration time {} is in the future",
            format_time(req.registered_at)
        ));
    }
    let name = req.name.as_str();
    let name_err = |what: String| err(ErrorKind::Name, format!("package name `{name}` {what}"));
    if is_reserved(root, name) {
        return name_err("is reserved".into());
    }
    let listed = listed_names(feed)?;
    if listed.contains(name) || root.owners.contains_key(name) {
        return name_err("is taken".into());
    }
    let pending: BTreeSet<String> = load_registrations(registrations)?
        .into_iter()
        .map(|r| r.name)
        .collect();
    if pending.contains(name) {
        return name_err("already has a pending claim".into());
    }
    let skeleton = confusable_skeleton(name);
    let others = listed
        .iter()
        .chain(&pending)
        .chain(root.owners.keys())
        .map(String::as_str)
        .chain(BUILTIN_RESERVED.iter().copied())
        .chain(root.reserved.iter().map(String::as_str));
    let mut confusable: Vec<&str> = others
        .filter(|other| *other != name && confusable_skeleton(other) == skeleton)
        .collect();
    confusable.sort_unstable();
    confusable.dedup();
    if !confusable.is_empty() {
        return name_err(format!(
            "is confusable with {}",
            confusable
                .iter()
                .map(|n| format!("`{n}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    Ok(())
}

/// The pending claims (not listed in the feed) that are at least [`CLAIM_LIFETIME`] old at
/// `now`, sorted by name.
pub fn expired_claims(feed: &Path, registrations: &Path, now: UnixTime) -> Result<Vec<String>> {
    let listed = listed_names(feed)?;
    Ok(load_registrations(registrations)?
        .into_iter()
        .filter(|r| !listed.contains(&r.name) && r.is_expired(now))
        .map(|r| r.name)
        .collect())
}

// ---------------------------------------------------------------------------
// Feed access for admission
// ---------------------------------------------------------------------------

pub(crate) fn read_feed_file(feed: &Path, rel: &str) -> Result<Option<Vec<u8>>> {
    let path = feed.join(rel);
    match fs::read(&path) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => err(
            ErrorKind::Transport,
            format!("cannot read `{}`: {e}", path.display()),
        ),
    }
}

pub(crate) fn require_feed_file(feed: &Path, rel: &str) -> Result<Vec<u8>> {
    match read_feed_file(feed, rel)? {
        Some(b) => Ok(b),
        None => err(
            ErrorKind::NotFound,
            format!("`{}` is missing", feed.join(rel).display()),
        ),
    }
}

/// The feed's current root: `root/1.root.json` verified as the anchor (self-signed by a
/// threshold of its root keys), then each `root/<n>.root.json` that follows, verified as
/// a successor.
pub fn load_feed_root(feed: &Path) -> Result<RootDoc> {
    load_feed_roots(feed).map(|(_, root)| root)
}

/// [`load_feed_root`], also returning the root the current one directly succeeds (verified
/// in the same chain walk), if the chain has more than one root.
pub fn load_feed_roots(feed: &Path) -> Result<(Option<RootDoc>, RootDoc)> {
    let first = root_path(1);
    let bytes = require_feed_file(feed, &first)?;
    let sig = require_feed_file(feed, &format!("{first}.sig"))?;
    let registry_id = RootDoc::parse(&bytes)?.registry_id;
    let mut root = verify_anchor(&bytes, &sig, &registry_id)?;
    let mut previous = None;
    loop {
        let next = root_path(root.version + 1);
        let Some(bytes) = read_feed_file(feed, &next)? else {
            return Ok((previous, root));
        };
        let sig = require_feed_file(feed, &format!("{next}.sig"))?;
        let successor = verify_successor(&root, &bytes, &sig)?;
        previous = Some(std::mem::replace(&mut root, successor));
    }
}

/// The feed's version list for `name`, if any, with its index signature verified against
/// `root` and its registry and name checked.
pub fn load_index(feed: &Path, root: &RootDoc, name: &str) -> Result<Option<IndexDoc>> {
    let path = PackageName::parse(name)?.index_path();
    let Some(bytes) = read_feed_file(feed, &path)? else {
        return Ok(None);
    };
    let sig = require_feed_file(feed, &format!("{path}.sig"))?;
    verify_index(root, name, &path, &bytes, &sig).map(Some)
}

/// Verifies the version list `bytes` read from `path` with its `.sig` against `root`'s
/// index keys, and checks its registry and name.
pub(crate) fn verify_index(
    root: &RootDoc,
    name: &str,
    path: &str,
    bytes: &[u8],
    sig: &[u8],
) -> Result<IndexDoc> {
    verify_threshold(
        &format!("version list for `{name}`"),
        bytes,
        &SigFile::parse(sig)?,
        &root.index_keys,
    )?;
    let index = IndexDoc::parse(bytes)?;
    if index.registry_id != root.registry_id || index.name != name {
        return err(
            ErrorKind::Substitution,
            format!(
                "version list for `{}/{}` stored at `{path}`",
                index.registry_id, index.name
            ),
        );
    }
    Ok(index)
}

// ---------------------------------------------------------------------------
// Release admission
// ---------------------------------------------------------------------------

/// Binds the tag to what was signed. A GitHub Actions workflow certificate names the ref
/// its run was triggered by; when that ref is a tag, it must be `refs/tags/v<version>` of
/// the record and agree with the intake tag, so a certificate from one tag's run cannot
/// authorize a record that claims another version.
fn check_signed_tag(evidence: &SigstoreEvidence, tag: &str, version: &str) -> Result<()> {
    if evidence.identity_kind != IdentityKind::Uri || evidence.issuer != GITHUB_ISSUER {
        return Ok(());
    }
    let Some((_, signed_ref)) = evidence.identity.rsplit_once('@') else {
        return Ok(());
    };
    if !signed_ref.starts_with("refs/tags/") {
        return Ok(());
    }
    let expected = format!("refs/tags/v{version}");
    if signed_ref != expected || tag != format!("v{version}") {
        return err(
            ErrorKind::Substitution,
            format!(
                "the signing certificate is from a run on `{signed_ref}`, but the record is \
                 version {version} published under tag `{tag}` (expected `{expected}`)"
            ),
        );
    }
    Ok(())
}

/// A release as found on a GitHub Release: the three files and the tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// `<name>-<version>.record.json`, the signed bytes.
    pub record: Vec<u8>,
    /// `<name>-<version>.sigstore.json`.
    pub bundle: Vec<u8>,
    /// `<name>-<version>.tar`.
    pub archive: Vec<u8>,
    /// The git tag the release was published under, such as `v0.1.0`.
    pub tag: String,
}

/// The result of a successful admission check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmitOutcome {
    /// A version not yet listed, signed by an authorized publisher.
    New {
        record: ReleaseRecord,
        evidence: SigstoreEvidence,
    },
    /// The version is already listed with exactly these record bytes: nothing to do.
    AlreadyListed { record: ReleaseRecord },
}

/// Checks the extracted archive in `dir` against the candidate `record` as a consumer
/// checks a fetched release: the manifest's name and version, and its dependency edges as
/// the same `(name, req)` set as the record's `dependencies`, every edge a dependency on
/// the record's registry. An archive manifest that does not parse is a [`ErrorKind::Publish`]
/// error too: either way the release is at fault.
///
/// Admission resolves nothing but registry dependencies from its own feed, so it also
/// refuses, before any resolver runs, a manifest with a `[workspace]` table or with a
/// `[dev-dependencies]` entry that is not a dependency on the record's registry (a `git`
/// or `path` source would make admission fetch or read outside the archive).
pub fn check_release_manifest(dir: &Path, record: &ReleaseRecord) -> Result<()> {
    crate::consume::check_manifest(dir, record).map_err(|e| match e {
        crate::consume::ManifestCheck::Mismatch(e) => e,
        crate::consume::ManifestCheck::Invalid(m) => invalid_manifest(&m),
    })?;
    // `check_manifest` read and parsed this file a moment ago.
    let text = fs::read_to_string(dir.join("trout.toml")).or_else(|e| {
        err(
            ErrorKind::Archive,
            format!("archive has no readable `trout.toml`: {e}"),
        )
    })?;
    let manifest = TroutManifest::parse_toml(&text).map_err(|m| invalid_manifest(&m))?;
    if manifest.workspace.is_some() {
        return err(
            ErrorKind::Publish,
            "archive `trout.toml` has a `[workspace]` table; a published package cannot",
        );
    }
    for d in manifest.dev_dependencies.values() {
        let same_registry = matches!(
            &d.source,
            DependencySource::Registry { registry_id } if *registry_id == record.registry_id
        );
        if !same_registry {
            return err(
                ErrorKind::Publish,
                format!(
                    "`dev-dependencies`: archive dependency `{}` is not a dependency on registry `{}`",
                    d.alias, record.registry_id
                ),
            );
        }
    }
    Ok(())
}

fn invalid_manifest(m: &trout_check::ManifestError) -> RegistryError {
    RegistryError::new(
        ErrorKind::Publish,
        format!(
            "archive `trout.toml` is invalid: error[{}]: {}",
            m.code, m.message
        ),
    )
}

/// Checks a candidate release before anything is extracted or run.
///
/// In order: the root is fresh at `now`; the record parses and is canonical with no unknown fields; it belongs to the
/// root's registry; the tag is `v<version>`; it names the package of `index` and
/// `registration`; the archive has the record's SHA-256 and size. A version already listed
/// with the same record digest is [`AdmitOutcome::AlreadyListed`]; with another digest it
/// is `Tampered`. Then the release must not be revoked, its Sigstore bundle must verify
/// against the root's trust material, a GitHub workflow certificate issued for a tag must
/// name `refs/tags/v<version>`, and the signer must be authorized by the root's override
/// for the package, else the index-signed owners when a version list exists (even an
/// empty owner list), else, for a first release, the registration's owner.
/// A registration that has expired at `now` is ignored.
pub fn admit_signed(
    feed_root: &RootDoc,
    index: Option<&IndexDoc>,
    registration: Option<&Registration>,
    c: &Candidate,
    now: UnixTime,
) -> Result<AdmitOutcome> {
    check_fresh(feed_root, now)?;
    let registration = registration.filter(|r| !r.is_expired(now));
    let record = ReleaseRecord::parse(&c.record)?;
    if record.to_bytes() != c.record {
        return schema(
            "the release record carries fields the release format does not define; \
             publish it with `trout publish`",
        );
    }
    let (name, version) = (record.name.as_str(), record.version.as_str());
    if record.registry_id != feed_root.registry_id {
        return err(
            ErrorKind::Substitution,
            format!(
                "release record is for registry `{}`, this feed is `{}`",
                record.registry_id, feed_root.registry_id
            ),
        );
    }
    if c.tag != format!("v{version}") {
        return err(
            ErrorKind::Substitution,
            format!(
                "tag `{}` does not match the record's version {version} (expected `v{version}`)",
                c.tag
            ),
        );
    }
    if let Some(idx) = index
        && (idx.registry_id != record.registry_id || idx.name != name)
    {
        return err(
            ErrorKind::Substitution,
            format!(
                "release record names `{name}`, the version list is for `{}`",
                idx.name
            ),
        );
    }
    if let Some(reg) = registration
        && reg.name != name
    {
        return err(
            ErrorKind::Substitution,
            format!(
                "release record names `{name}`, the registration is for `{}`",
                reg.name
            ),
        );
    }
    let archive_sha = sha256_hex(&c.archive);
    if archive_sha != record.archive.sha256 || c.archive.len() as u64 != record.archive.size {
        return err(
            ErrorKind::Digest,
            format!(
                "`{name}` {version}: archive is {} bytes with SHA-256 {archive_sha}; the record \
                 names {} bytes with SHA-256 {}",
                c.archive.len(),
                record.archive.size,
                record.archive.sha256
            ),
        );
    }
    let record_sha = sha256_hex(&c.record);
    if let Some(r) = feed_root.revocation(name, version, &record_sha) {
        return err(
            ErrorKind::Revoked,
            format!("`{name}` {version} was revoked: {}", r.reason),
        );
    }
    if let Some(entry) = index.and_then(|i| i.entry(version)) {
        if entry.record_sha256 == record_sha {
            return Ok(AdmitOutcome::AlreadyListed { record });
        }
        return err(
            ErrorKind::Tampered,
            format!(
                "`{name}` {version} is already published with another release record; \
                 versions are never reused"
            ),
        );
    }
    let evidence = verify_bundle(&c.bundle, &c.record, &feed_root.sigstore)?;
    check_signed_tag(&evidence, &c.tag, version)?;
    // A pending claim authorizes only a first release: once a version list exists, its
    // owners (or a root override) govern, even when it names none.
    let owners: Vec<Authorization> = match index {
        Some(idx) => idx.owners.clone(),
        None => registration.map(|r| vec![r.owner()]).unwrap_or_default(),
    };
    check_authorized(feed_root, name, &owners, &evidence)?;
    Ok(AdmitOutcome::New { record, evidence })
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

    /// Every character the CLI escapes before printing is refused in a reason, including
    /// the left-to-right, right-to-left and Arabic letter marks.
    #[test]
    fn reasons_reject_every_display_unsafe_character() {
        for c in [
            '\u{200e}',
            '\u{200f}',
            '\u{061c}',
            '\u{7f}',
            '\u{85}',
            '\u{9b}',
            '\u{1b}',
            '\u{200b}',
            '\u{feff}',
            '\u{2060}',
            '\u{e0041}',
            '\u{ad}',
        ] {
            assert!(
                validate_reason(&format!("bad {c} reason")).is_err(),
                "{:x}",
                c as u32
            );
        }
        for c in (0..=0x10ffffu32).filter_map(char::from_u32) {
            assert_eq!(
                validate_reason(&format!("r{c}r")).is_err(),
                is_display_unsafe(c),
                "{:x}",
                c as u32
            );
        }
    }
}
