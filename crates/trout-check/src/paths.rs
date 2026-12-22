//! Filesystem identities shared by the project resolver and the language server.
use std::{
    fmt::Write,
    path::{Path, PathBuf},
};

pub fn manifest_entry(root: &Path, entry: &str) -> PathBuf {
    root.join(entry.replace('\\', "/"))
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
    for &b in path {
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
    let rest = uri.strip_prefix("file://")?;
    let slash = rest.find('/')?;
    let (authority, path) = rest.split_at(slash);
    let mut bytes = Vec::new();
    if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
        if !cfg!(windows)
            || !authority
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
        {
            return None;
        }
        bytes.extend_from_slice(b"//");
        bytes.extend_from_slice(authority.as_bytes());
    }
    if path.contains(['?', '#']) {
        return None;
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
        } else {
            b
        };
        if c == 0 {
            return None;
        }
        bytes.push(c);
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Some(std::ffi::OsString::from_vec(bytes).into())
    }
    #[cfg(not(unix))]
    {
        let local = bytes
            .strip_prefix(b"/")
            .filter(|p| drive(p))
            .unwrap_or(&bytes);
        String::from_utf8(local.to_vec()).ok().map(PathBuf::from)
    }
}
