//! Deterministic POSIX ustar archives and a safe extractor for untrusted ones.
//!
//! The writer emits uncompressed ustar with entries under `<root>/`, sorted by path, mode
//! 0644 (files) or 0755 (directories), uid/gid 0, empty owner names, mtime 0, and only regular
//! files and directories. The reader accepts exactly the archives the writer could produce:
//! it parses, re-serializes and compares bytes, so every non-canonical variant is rejected by
//! one rule. Explicit checks run first so that errors name the offending entry.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Write;
use std::path::Path;

use crate::error::{ErrorKind, Result, err};

const BLOCK: usize = 512;
const NAME_LEN: usize = 100;
const PREFIX_LEN: usize = 155;
const MAX_SIZE_FIELD: u64 = 0o77_777_777_777;

/// A regular file in an archive. `path` is relative to the archive root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveEntry {
    pub path: String,
    pub contents: Vec<u8>,
}

/// Bounds enforced while reading an untrusted archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveLimits {
    /// Maximum number of headers (files and directories, including the root).
    pub max_entries: usize,
    /// Maximum sum of file sizes.
    pub max_total_bytes: u64,
    /// Maximum size of one file.
    pub max_file_bytes: u64,
}

impl ArchiveLimits {
    pub const DEFAULT: ArchiveLimits = ArchiveLimits {
        max_entries: 4096,
        max_total_bytes: 64 * 1024 * 1024,
        max_file_bytes: 8 * 1024 * 1024,
    };
}

/// Windows reserved device names (case-insensitive, with or without an extension).
fn is_reserved_name(component: &str) -> bool {
    let stem = component
        .split('.')
        .next()
        .unwrap_or(component)
        .to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && matches!(stem.as_bytes()[3], b'1'..=b'9'))
}

/// Components are limited to `[A-Za-z0-9._-]+`, may not end in `.`, and may not be device names.
fn check_component(path: &str, component: &str) -> Result<()> {
    if !component
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return err(
            ErrorKind::Archive,
            format!("entry `{path}` has a component outside [A-Za-z0-9._-]"),
        );
    }
    if component.ends_with('.') {
        return err(
            ErrorKind::Archive,
            format!("entry `{path}` has a component ending in `.`"),
        );
    }
    if is_reserved_name(component) {
        return err(
            ErrorKind::Archive,
            format!("entry `{path}` uses the reserved device name `{component}`"),
        );
    }
    Ok(())
}

/// Checks one path component or a relative path made of components.
fn check_relative_path(path: &str) -> Result<()> {
    if path.is_empty() {
        return err(ErrorKind::Archive, "entry path is empty");
    }
    if path.starts_with('/') {
        return err(
            ErrorKind::Archive,
            format!("entry `{path}` is an absolute path"),
        );
    }
    if path.chars().any(|c| c.is_control() || c == '\\') {
        return err(
            ErrorKind::Archive,
            format!("entry `{path}` contains a control character or backslash"),
        );
    }
    for component in path.split('/') {
        match component {
            "" => {
                return err(
                    ErrorKind::Archive,
                    format!("entry `{path}` has an empty component"),
                );
            }
            "." | ".." => {
                return err(
                    ErrorKind::Archive,
                    format!("entry `{path}` contains a `{component}` component"),
                );
            }
            _ => check_component(path, component)?,
        }
    }
    Ok(())
}

fn check_root(root: &str) -> Result<()> {
    check_relative_path(root)?;
    if root.contains('/') {
        return err(
            ErrorKind::Archive,
            format!("archive root `{root}` must be a single component"),
        );
    }
    Ok(())
}

/// Splits a full entry name into ustar `(prefix, name)`; directories carry a trailing `/`.
fn split_name(path: &str, is_dir: bool) -> Result<(String, String)> {
    let full = if is_dir {
        format!("{path}/")
    } else {
        path.to_string()
    };
    if full.len() <= NAME_LEN {
        return Ok((String::new(), full));
    }
    let searchable = full.trim_end_matches('/').len();
    for (i, _) in full[..searchable].match_indices('/').rev() {
        if i <= PREFIX_LEN && full.len() - i - 1 <= NAME_LEN {
            return Ok((full[..i].to_string(), full[i + 1..].to_string()));
        }
    }
    err(
        ErrorKind::Archive,
        format!("path `{path}` cannot be stored in a ustar header (name/prefix limits)"),
    )
}

fn octal(field: &mut [u8], value: u64) {
    let digits = field.len() - 1;
    let text = format!("{value:0digits$o}");
    field[..digits].copy_from_slice(text.as_bytes());
    field[digits] = 0;
}

fn build_header(path: &str, is_dir: bool, size: u64) -> Result<[u8; BLOCK]> {
    let (prefix, name) = split_name(path, is_dir)?;
    let mut h = [0u8; BLOCK];
    h[..name.len()].copy_from_slice(name.as_bytes());
    octal(&mut h[100..108], if is_dir { 0o755 } else { 0o644 });
    octal(&mut h[108..116], 0);
    octal(&mut h[116..124], 0);
    octal(&mut h[124..136], size);
    octal(&mut h[136..148], 0);
    h[148..156].copy_from_slice(b"        ");
    h[156] = if is_dir { b'5' } else { b'0' };
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    octal(&mut h[329..337], 0);
    octal(&mut h[337..345], 0);
    h[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
    let sum: u32 = h.iter().map(|b| u32::from(*b)).sum();
    h[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
    h[155] = b' ';
    Ok(h)
}

/// Rejects duplicate paths, case-insensitive collisions and file/directory conflicts.
fn check_entry_set(entries: &[ArchiveEntry]) -> Result<()> {
    let mut files = HashSet::new();
    let mut dirs = BTreeSet::new();
    for e in entries {
        check_relative_path(&e.path)?;
        if !files.insert(e.path.as_str()) {
            return err(ErrorKind::Archive, format!("duplicate entry `{}`", e.path));
        }
        let mut end = 0;
        while let Some(i) = e.path[end..].find('/') {
            end += i;
            dirs.insert(&e.path[..end]);
            end += 1;
        }
    }
    let mut folded: HashMap<String, &str> = HashMap::new();
    for p in files.iter().chain(dirs.iter()) {
        if files.contains(p) && dirs.contains(p) {
            return err(
                ErrorKind::Archive,
                format!("`{p}` is both a file and a directory"),
            );
        }
        if let Some(other) = folded.insert(p.to_lowercase(), p)
            && other != *p
        {
            let (a, b) = if other < *p { (other, *p) } else { (*p, other) };
            return err(
                ErrorKind::Archive,
                format!("entries `{a}` and `{b}` differ only by case"),
            );
        }
    }
    Ok(())
}

/// Serializes `entries` (files, paths relative to `root`) as a deterministic ustar archive.
pub fn write_tar(root: &str, entries: &[ArchiveEntry]) -> Result<Vec<u8>> {
    check_root(root)?;
    check_entry_set(entries)?;
    // Logical path -> contents; `None` marks a directory. Sorted bytewise, so parents precede children.
    let mut nodes: BTreeMap<String, Option<&[u8]>> = BTreeMap::new();
    nodes.insert(root.to_string(), None);
    for e in entries {
        let mut end = 0;
        while let Some(i) = e.path[end..].find('/') {
            end += i;
            nodes.insert(format!("{root}/{}", &e.path[..end]), None);
            end += 1;
        }
        nodes.insert(format!("{root}/{}", e.path), Some(&e.contents));
    }
    let mut out = Vec::new();
    for (path, data) in &nodes {
        match data {
            None => out.extend_from_slice(&build_header(path, true, 0)?),
            Some(bytes) => {
                let len = bytes.len() as u64;
                if len > MAX_SIZE_FIELD {
                    return err(
                        ErrorKind::Archive,
                        format!("file `{path}` is too large for ustar"),
                    );
                }
                out.extend_from_slice(&build_header(path, false, len)?);
                out.extend_from_slice(bytes);
                out.resize(out.len().div_ceil(BLOCK) * BLOCK, 0);
            }
        }
    }
    out.extend_from_slice(&[0u8; 2 * BLOCK]);
    Ok(out)
}

fn parse_octal(field: &[u8], what: &str) -> Result<u64> {
    let end = field
        .iter()
        .position(|b| *b == 0 || *b == b' ')
        .unwrap_or(field.len());
    let digits = &field[..end];
    if digits.is_empty() || digits.len() > 21 || !digits.iter().all(|b| (b'0'..=b'7').contains(b)) {
        return err(
            ErrorKind::Archive,
            format!("invalid octal {what} field in header"),
        );
    }
    Ok(digits
        .iter()
        .fold(0u64, |acc, b| (acc << 3) | u64::from(b - b'0')))
}

fn field_str<'a>(field: &'a [u8], what: &str) -> Result<&'a str> {
    let end = field.iter().position(|b| *b == 0).unwrap_or(field.len());
    match std::str::from_utf8(&field[..end]) {
        Ok(s) => Ok(s),
        Err(_) => err(ErrorKind::Archive, format!("{what} is not valid UTF-8")),
    }
}

/// Parses and validates an untrusted archive, returning its files sorted by relative path.
pub fn read_tar(
    bytes: &[u8],
    expected_root: &str,
    limits: &ArchiveLimits,
) -> Result<Vec<ArchiveEntry>> {
    check_root(expected_root)?;
    if !bytes.len().is_multiple_of(BLOCK) {
        return err(
            ErrorKind::Archive,
            "archive length is not a multiple of 512 bytes",
        );
    }
    let root_prefix = format!("{expected_root}/");
    let mut entries = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut dirs_seen: HashSet<String> = HashSet::new();
    let mut count = 0usize;
    let mut total = 0u64;
    let mut offset = 0usize;
    let mut saw_root = false;
    loop {
        let Some(block) = bytes.get(offset..offset + BLOCK) else {
            return err(
                ErrorKind::Archive,
                "archive is missing its end-of-archive marker",
            );
        };
        offset += BLOCK;
        if block.iter().all(|b| *b == 0) {
            break;
        }
        count += 1;
        if count > limits.max_entries {
            return err(
                ErrorKind::Archive,
                format!("archive has more than {} entries", limits.max_entries),
            );
        }
        if &block[257..263] != b"ustar\0" || &block[263..265] != b"00" {
            return err(ErrorKind::Archive, "header is not POSIX ustar");
        }
        let mut sum_block = [0u8; BLOCK];
        sum_block.copy_from_slice(block);
        sum_block[148..156].copy_from_slice(b"        ");
        let computed: u32 = sum_block.iter().map(|b| u32::from(*b)).sum();
        if u64::from(computed) != parse_octal(&block[148..156], "checksum")? {
            return err(ErrorKind::Archive, "header checksum mismatch");
        }
        let name = field_str(&block[..NAME_LEN], "entry name")?;
        let prefix = field_str(&block[345..345 + PREFIX_LEN], "entry prefix")?;
        let full = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}/{name}")
        };
        let flag = block[156];
        let size = parse_octal(&block[124..136], "size")?;
        match flag {
            b'0' | b'5' => {}
            b'2' | b'1' => {
                return err(
                    ErrorKind::Archive,
                    format!("entry `{full}` is a link, which is not allowed"),
                );
            }
            other => {
                return err(
                    ErrorKind::Archive,
                    format!(
                        "entry `{full}` has unsupported type `{}`",
                        other.escape_ascii()
                    ),
                );
            }
        }
        let is_dir = flag == b'5';
        let logical = if is_dir {
            match full.strip_suffix('/') {
                Some(s) => s,
                None => {
                    return err(
                        ErrorKind::Archive,
                        format!("directory `{full}` lacks a trailing `/`"),
                    );
                }
            }
        } else {
            full.as_str()
        };
        if is_dir && size != 0 {
            return err(
                ErrorKind::Archive,
                format!("directory `{full}` has a non-zero size"),
            );
        }
        check_relative_path(logical)?;
        if !seen.insert(logical.to_string()) {
            return err(ErrorKind::Archive, format!("duplicate entry `{logical}`"));
        }
        let is_root = logical == expected_root;
        if !is_root && !logical.starts_with(&root_prefix) {
            return err(
                ErrorKind::Archive,
                format!("entry `{logical}` is outside the expected root `{expected_root}`"),
            );
        }
        if !is_root {
            let parent = logical.rsplit_once('/').map_or("", |(p, _)| p);
            if !dirs_seen.contains(parent) {
                return err(
                    ErrorKind::Archive,
                    format!("entry `{logical}` appears before its parent directory `{parent}/`"),
                );
            }
        }
        if is_dir {
            dirs_seen.insert(logical.to_string());
        }
        if is_root {
            if !is_dir {
                return err(
                    ErrorKind::Archive,
                    format!("archive root `{logical}` is not a directory"),
                );
            }
            saw_root = true;
        }
        let padded = (size as usize).div_ceil(BLOCK).saturating_mul(BLOCK);
        if is_dir {
            continue;
        }
        if size > limits.max_file_bytes {
            return err(
                ErrorKind::Archive,
                format!(
                    "entry `{logical}` exceeds the {} byte file limit",
                    limits.max_file_bytes
                ),
            );
        }
        total += size;
        if total > limits.max_total_bytes {
            return err(
                ErrorKind::Archive,
                format!(
                    "archive exceeds the {} byte total limit",
                    limits.max_total_bytes
                ),
            );
        }
        let Some(data) = bytes.get(offset..offset.saturating_add(padded)) else {
            return err(
                ErrorKind::Archive,
                format!("entry `{logical}` is truncated"),
            );
        };
        offset += padded;
        let (contents, pad) = data.split_at(size as usize);
        if pad.iter().any(|b| *b != 0) {
            return err(
                ErrorKind::Archive,
                format!("entry `{logical}` has non-zero padding"),
            );
        }
        entries.push(ArchiveEntry {
            path: logical[root_prefix.len()..].to_string(),
            contents: contents.to_vec(),
        });
    }
    if !saw_root {
        return err(
            ErrorKind::Archive,
            format!("archive has no `{expected_root}/` root entry"),
        );
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    check_entry_set(&entries)?;
    if write_tar(expected_root, &entries)? != bytes {
        return err(
            ErrorKind::Archive,
            "archive is not in canonical form (ordering, modes, owners, mtime, padding, empty directories or trailing data differ)",
        );
    }
    Ok(entries)
}

fn io_err(what: &str, e: std::io::Error) -> crate::error::RegistryError {
    crate::error::RegistryError::new(ErrorKind::Transport, format!("{what}: {e}"))
}

/// Validates an untrusted archive and writes its files into the empty directory `dest`.
pub fn extract_tar(
    bytes: &[u8],
    expected_root: &str,
    limits: &ArchiveLimits,
    dest: &Path,
) -> Result<()> {
    let entries = read_tar(bytes, expected_root, limits)?;
    let meta = std::fs::symlink_metadata(dest)
        .map_err(|e| io_err("cannot inspect extraction directory", e))?;
    if trout_check::paths::is_link(&meta) || !meta.is_dir() {
        return err(ErrorKind::Archive, "expected a real extraction directory");
    }
    let mut listing = std::fs::read_dir(dest)
        .map_err(|e| io_err(&format!("cannot read destination `{}`", dest.display()), e))?;
    if listing.next().is_some() {
        return err(
            ErrorKind::Archive,
            format!("extraction destination `{}` is not empty", dest.display()),
        );
    }
    for entry in &entries {
        if !Path::new(&entry.path)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            return err(
                ErrorKind::Archive,
                format!("entry `{}` is not a plain relative path", entry.path),
            );
        }
        let target = dest.join(&entry.path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| io_err(&format!("cannot create `{}`", parent.display()), e))?;
        }
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map_err(|e| io_err(&format!("cannot create `{}`", target.display()), e))?;
        file.write_all(&entry.contents)
            .map_err(|e| io_err(&format!("cannot write `{}`", target.display()), e))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o644))
                .map_err(|e| io_err(&format!("cannot chmod `{}`", target.display()), e))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use trout_core::sha256_hex;

    const ROOT: &str = "demo-1.0.0";

    fn file(path: &str, contents: &str) -> ArchiveEntry {
        ArchiveEntry {
            path: path.to_string(),
            contents: contents.as_bytes().to_vec(),
        }
    }

    fn sample() -> Vec<ArchiveEntry> {
        vec![file("dir/b.txt", "world\n"), file("a.txt", "hello\n")]
    }

    /// Independent header builder for hostile archives (valid checksum, caller-chosen fields).
    fn raw_header(name: &str, typeflag: u8, size: usize, linkname: &str) -> [u8; 512] {
        let mut h = [0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[100..108].copy_from_slice(b"0000644\0");
        h[108..116].copy_from_slice(b"0000000\0");
        h[116..124].copy_from_slice(b"0000000\0");
        h[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
        h[136..148].copy_from_slice(b"00000000000\0");
        h[148..156].copy_from_slice(b"        ");
        h[156] = typeflag;
        h[157..157 + linkname.len()].copy_from_slice(linkname.as_bytes());
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        h[329..337].copy_from_slice(b"0000000\0");
        h[337..345].copy_from_slice(b"0000000\0");
        let sum: u32 = h.iter().map(|b| u32::from(*b)).sum();
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        h
    }

    /// Builds an archive from (name, typeflag, data) triples.
    fn raw_archive(items: &[(&str, u8, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        for (name, flag, data) in items {
            out.extend_from_slice(&raw_header(name, *flag, data.len(), ""));
            out.extend_from_slice(data);
            out.resize(out.len().div_ceil(512) * 512, 0);
        }
        out.extend_from_slice(&[0u8; 1024]);
        out
    }

    fn assert_archive_err(bytes: &[u8], limits: &ArchiveLimits, needle: &str) {
        let e = read_tar(bytes, ROOT, limits).expect_err(needle);
        assert_eq!(e.kind, ErrorKind::Archive, "{e}");
        assert_eq!(e.code(), "E0519");
        assert!(
            e.message.contains(needle),
            "`{}` lacks `{needle}`",
            e.message
        );
    }

    #[test]
    fn tar_golden_bytes() {
        let bytes = write_tar(ROOT, &sample()).unwrap();
        assert_eq!(bytes.len() % 512, 0);
        assert_eq!(
            sha256_hex(&bytes),
            "a2ee2317e917f6e6cfc3eee25385e518992dee350385264e9cb568f4e0886a18"
        );
    }

    #[test]
    fn tar_is_order_independent() {
        let a = write_tar(ROOT, &sample()).unwrap();
        let mut rev = sample();
        rev.reverse();
        assert_eq!(a, write_tar(ROOT, &rev).unwrap());
    }

    #[test]
    fn tar_roundtrip() {
        let bytes = write_tar(ROOT, &sample()).unwrap();
        let got = read_tar(&bytes, ROOT, &ArchiveLimits::DEFAULT).unwrap();
        assert_eq!(
            got,
            vec![file("a.txt", "hello\n"), file("dir/b.txt", "world\n")]
        );
        let long = format!("{}/{}", "d".repeat(90), "f".repeat(90));
        let e = vec![file(&long, "x"), file("empty", "")];
        let bytes = write_tar(ROOT, &e).unwrap();
        assert_eq!(
            read_tar(&bytes, ROOT, &ArchiveLimits::DEFAULT)
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn extract_rejects_hostile_entries() {
        let d = ArchiveLimits::DEFAULT;
        let root_dir = ("demo-1.0.0/", b'5', &b""[..]);
        let ok = ("demo-1.0.0/a.tr", b'0', &b"x"[..]);

        let a = raw_archive(&[root_dir, ("demo-1.0.0/l", b'2', b"")]);
        assert_archive_err(&a, &d, "demo-1.0.0/l");
        let a = raw_archive(&[root_dir, ("demo-1.0.0/../x", b'0', b"x")]);
        assert_archive_err(&a, &d, "..");
        let a = raw_archive(&[root_dir, ("/etc/passwd", b'0', b"x")]);
        assert_archive_err(&a, &d, "/etc/passwd");
        let a = raw_archive(&[root_dir, ("other/x", b'0', b"x")]);
        assert_archive_err(&a, &d, "other/x");
        let a = raw_archive(&[root_dir, ok, ok]);
        assert_archive_err(&a, &d, "duplicate");
        let a = raw_archive(&[root_dir, ok, ("demo-1.0.0/A.tr", b'0', b"y")]);
        assert_archive_err(&a, &d, "A.tr");

        let mut a = write_tar(ROOT, &sample()).unwrap();
        // First file entry is `a.txt`: root header at 0, its header at 512, data at 1024.
        a[1024 + 100] = 1;
        assert_archive_err(&a, &d, "padding");

        let big = write_tar(ROOT, &[file("big", &"z".repeat(100))]).unwrap();
        let small = ArchiveLimits {
            max_file_bytes: 99,
            ..d
        };
        assert_archive_err(&big, &small, "big");
        let tot = ArchiveLimits {
            max_total_bytes: 99,
            ..d
        };
        assert_archive_err(&big, &tot, "total");
        let many = write_tar(ROOT, &[file("a", "1"), file("b", "2")]).unwrap();
        let few = ArchiveLimits {
            max_entries: 2,
            ..d
        };
        assert_archive_err(&many, &few, "entries");
    }

    #[test]
    fn read_rejects_non_canonical_and_truncated() {
        let good = write_tar(ROOT, &sample()).unwrap();
        let d = ArchiveLimits::DEFAULT;
        assert!(read_tar(&good[..good.len() - 512], ROOT, &d).is_err());
        let mut extra = good.clone();
        extra.extend_from_slice(&[0u8; 512]);
        assert!(read_tar(&extra, ROOT, &d).is_err());
        let mut mode = good.clone();
        mode[100..108].copy_from_slice(b"0000600\0");
        assert!(read_tar(&mode, ROOT, &d).is_err());
        let e = read_tar(&good, "other-1.0.0", &d).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Archive);
    }

    #[test]
    fn write_rejects_long_paths() {
        let long = "a".repeat(256);
        let e = write_tar(ROOT, &[file(&long, "x")]).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Archive);
        let one_component = "a".repeat(120);
        let e = write_tar(ROOT, &[file(&one_component, "x")]).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Archive);
        let bad = [".", "..", "a/../b", "/abs", "a//b", "a\\b", ""];
        for p in bad {
            assert!(write_tar(ROOT, &[file(p, "x")]).is_err(), "{p}");
        }
        assert!(write_tar(ROOT, &[file("a", "x"), file("a", "y")]).is_err());
        assert!(write_tar(ROOT, &[file("a", "x"), file("a/b", "y")]).is_err());
    }

    #[test]
    fn rejects_windows_unsafe_and_non_ascii_names() {
        let d = ArchiveLimits::DEFAULT;
        for bad in [
            "a:b.tr",
            "con.tr",
            "Nul.txt",
            "x.",
            "\u{fc}.tr",
            "dir /x.tr",
            "COM1",
            "lpt9.x",
        ] {
            assert!(
                write_tar(ROOT, &[file(bad, "x")]).is_err(),
                "writer accepted {bad}"
            );
            let full = format!("demo-1.0.0/{bad}");
            let a = raw_archive(&[("demo-1.0.0/", b'5', b""), (&full, b'0', b"x")]);
            assert_archive_err(&a, &d, bad);
        }
        assert!(write_tar(ROOT, &[file("com10.tr", "x"), file("console", "y")]).is_ok());
    }

    #[test]
    fn rejects_entry_before_parent_dir() {
        let d = ArchiveLimits::DEFAULT;
        let a = raw_archive(&[
            ("demo-1.0.0/", b'5', b""),
            ("demo-1.0.0/dir/b.txt", b'0', b"x"),
        ]);
        assert_archive_err(&a, &d, "parent directory");
        let a = raw_archive(&[("demo-1.0.0/a.txt", b'0', b"x"), ("demo-1.0.0/", b'5', b"")]);
        assert_archive_err(&a, &d, "parent directory");
    }

    #[test]
    fn extract_writes_files() {
        let bytes = write_tar(ROOT, &sample()).unwrap();
        let dir = std::env::temp_dir().join(format!("trout-archive-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        extract_tar(&bytes, ROOT, &ArchiveLimits::DEFAULT, &dir).unwrap();
        assert_eq!(std::fs::read(dir.join("dir/b.txt")).unwrap(), b"world\n");
        assert_eq!(std::fs::read(dir.join("a.txt")).unwrap(), b"hello\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(dir.join("a.txt"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(m & 0o777, 0o644);
        }
        // Non-empty destination is refused.
        let e = extract_tar(&bytes, ROOT, &ArchiveLimits::DEFAULT, &dir).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Archive);
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[cfg(any(unix, windows))]
    #[test]
    fn redirected_extraction_root_is_refused_before_writing_bytes() {
        let base = std::env::temp_dir().join(format!("archive-links-{}", std::process::id()));
        let real = base.join("real");
        let link = base.join("link");
        std::fs::create_dir_all(&real).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, &link).unwrap();
        #[cfg(windows)]
        assert!(
            std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .arg(&link)
                .arg(&real)
                .status()
                .unwrap()
                .success()
        );
        let bytes = write_tar(ROOT, &sample()).unwrap();
        let e = extract_tar(&bytes, ROOT, &ArchiveLimits::DEFAULT, &link).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Archive);
        assert_eq!(std::fs::read_dir(&real).unwrap().count(), 0);
        std::fs::remove_dir_all(base).unwrap();
    }
}
