//! Filesystem identities shared by the project resolver and the language server.
use std::{
    fmt::Write,
    path::{Path, PathBuf},
};

pub fn manifest_entry(root: &Path, entry: &str) -> PathBuf {
    root.join(entry.replace(['/', '\\'], std::path::MAIN_SEPARATOR_STR))
}

fn drive(path: &[u8]) -> bool {
    path.len() >= 3
        && path[0].is_ascii_alphabetic()
        && path[1] == b':'
        && matches!(path[2], b'/' | b'\\')
}

pub fn file_uri(path: &Path) -> String {
    let raw = path.as_os_str().as_encoded_bytes();
    let native = path.canonicalize().unwrap_or_else(|_| {
        if drive(raw) || raw.starts_with(br"\\") {
            path.to_owned()
        } else {
            std::path::absolute(path).unwrap_or_else(|_| path.to_owned())
        }
    });
    let bytes = native.as_os_str().as_encoded_bytes();
    let windows = drive(bytes) || bytes.starts_with(br"\\") || cfg!(windows);
    let bytes = if let Some(share) = bytes.strip_prefix(br"\\?\UNC\") {
        [b"//", share].concat()
    } else {
        bytes.strip_prefix(br"\\?\").unwrap_or(bytes).to_vec()
    };
    let mut uri = String::from("file://");
    if drive(&bytes) {
        uri.push('/');
    }
    let path = if windows && (bytes.starts_with(br"\\") || bytes.starts_with(b"//")) {
        &bytes[2..]
    } else {
        &bytes
    };
    for (index, &b) in path.iter().enumerate() {
        if index == 0 && drive(path) {
            uri.push(b.to_ascii_uppercase() as char);
            continue;
        }
        if windows && b == b'\\' {
            uri.push('/');
        } else if b.is_ascii_alphanumeric() || b"-._~/:".contains(&b) {
            uri.push(b as char);
        } else {
            write!(uri, "%{b:02X}").unwrap();
        }
    }
    uri
}

pub fn path_from_uri(uri: &str) -> Option<PathBuf> {
    if !uri.get(..7)?.eq_ignore_ascii_case("file://") || uri.chars().any(char::is_control) {
        return None;
    }
    let rest = &uri[7..];
    let slash = rest.find('/')?;
    let (authority, path) = rest.split_at(slash);
    let mut bytes = Vec::new();
    if path.starts_with("//") || path.contains(['?', '#']) {
        return None;
    }
    let remote = !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost");
    if remote {
        if !cfg!(windows)
            || matches!(authority, "." | "..")
            || !authority
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
        {
            return None;
        }
        bytes.extend_from_slice(b"//");
        bytes.extend_from_slice(authority.as_bytes());
    }
    let mut iter = path.bytes();
    while let Some(b) = iter.next() {
        let c = if b == b'%' {
            let high = (iter.next()? as char).to_digit(16)?;
            let low = (iter.next()? as char).to_digit(16)?;
            let decoded = (high * 16 + low) as u8;
            if decoded == b'/' || (cfg!(windows) && decoded == b'\\') {
                return None;
            }
            decoded
        } else if b == b'\\' {
            // Some Windows clients send native drive separators. Never accept a
            // backslash that could turn a local URI into a network/device path.
            if !cfg!(windows)
                || remote
                || bytes.len() < 3
                || !bytes[1].is_ascii_alphabetic()
                || bytes[2] != b':'
            {
                return None;
            }
            b'/'
        } else {
            b
        };
        if c == 0 {
            return None;
        }
        bytes.push(c);
    }
    if bytes.starts_with(b"/")
        && bytes.get(1).is_some_and(u8::is_ascii_alphabetic)
        && bytes.get(2) == Some(&b':')
        && !drive(&bytes[1..])
    {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Some(std::ffi::OsString::from_vec(bytes).into())
    }
    #[cfg(not(unix))]
    {
        let path = String::from_utf8(bytes).ok()?;
        let local = path
            .strip_prefix('/')
            .filter(|s| drive(s.as_bytes()))
            .unwrap_or(&path);
        let components = if remote {
            let (_, share_path) = local[2..].split_once('/')?;
            if !component(share_path.split('/').next()?) {
                return None;
            }
            share_path
        } else {
            local
                .get(2..)
                .filter(|_| drive(local.as_bytes()))
                .unwrap_or(local)
        };
        if components
            .split('/')
            .any(|s| !matches!(s, "" | "." | "..") && !component(s))
        {
            return None;
        }
        Some(PathBuf::from(
            local.replace('/', std::path::MAIN_SEPARATOR_STR),
        ))
    }
}

/// Collapse existing file aliases while retaining the first spelling for diagnostics.
/// A missing input must still reach the normal read error path.
pub fn unique_inputs(paths: &[String]) -> Vec<&String> {
    let mut seen = std::collections::BTreeSet::new();
    paths
        .iter()
        .filter(|p| {
            paths.len() < 2
                || match Path::new(p).canonicalize() {
                    Ok(path) => seen.insert(path),
                    Err(_) => true,
                }
        })
        .collect()
}

/// A junction and a symlink can both redirect a directory walk.
pub fn is_link(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    meta.is_symlink()
}

pub(crate) fn component(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    !name.is_empty()
        && !name.ends_with(['.', ' '])
        && !name.contains(['<', '>', ':', '"', '/', '\\', '|', '?', '*'])
        && !name.chars().any(char::is_control)
        && !matches!(
            stem.as_str(),
            "CON" | "AUX" | "PRN" | "NUL" | "CONIN$" | "CONOUT$"
        )
        && !stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|s| {
                matches!(
                    s,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
}

/// Portable identifiers never inherit a native prefix or a drive's current directory.
pub(crate) fn relative(text: &str) -> Option<String> {
    relative_with_parents(text).filter(|path| !path.split('/').any(|s| s == ".."))
}

pub(crate) fn relative_with_parents(text: &str) -> Option<String> {
    if text.is_empty() || text.starts_with(['/', '\\']) {
        return None;
    }
    let parts: Vec<_> = text
        .split(['/', '\\'])
        .filter(|s| !matches!(*s, "" | "."))
        .collect();
    if !parts.iter().all(|part| *part == ".." || component(part)) {
        return None;
    }
    Some(if parts.is_empty() {
        ".".into()
    } else {
        parts.join("/")
    })
}

pub(crate) fn invalid(path: &Path) -> crate::ManifestError {
    crate::ManifestError {
        code: "E0164",
        message: format!("ambiguous or non-portable package path {}", path.display()),
    }
}

pub(crate) fn portable_component(name: &std::ffi::OsStr) -> Result<&str, crate::ManifestError> {
    name.to_str()
        .filter(|s| component(s))
        .ok_or_else(|| invalid(Path::new(name)))
}
