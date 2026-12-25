//! Trout processes own their environment edits. Native libraries may read
//! libc's environment concurrently, so leave its storage to the host.
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{self, ErrorKind};
use std::path::PathBuf;

#[derive(Debug, Default)]
pub(crate) struct Environment {
    edits: BTreeMap<String, Option<String>>,
    staged_key: Option<String>,
}

fn key(bytes: &[u8]) -> io::Result<&str> {
    std::str::from_utf8(bytes)
        .ok()
        .filter(|s| !s.is_empty() && !s.contains(['=', '\0']))
        .ok_or_else(|| ErrorKind::InvalidInput.into())
}

impl Environment {
    pub(crate) fn stage_key(&mut self, bytes: &[u8]) {
        self.staged_key = key(bytes).ok().map(str::to_owned);
    }

    pub(crate) fn set(&mut self, bytes: &[u8]) -> io::Result<()> {
        let key = self.staged_key.take().ok_or(ErrorKind::InvalidInput)?;
        let value = std::str::from_utf8(bytes)
            .ok()
            .filter(|v| !v.contains('\0'))
            .ok_or(ErrorKind::InvalidInput)?;
        self.edits.insert(key, Some(value.to_owned()));
        Ok(())
    }

    pub(crate) fn remove(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.edits.insert(key(bytes)?.to_owned(), None);
        Ok(())
    }

    pub(crate) fn get(&self, key: &str) -> Option<OsString> {
        match self.edits.get(key) {
            Some(value) => value.as_deref().map(OsString::from),
            None => std::env::var_os(key),
        }
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn apply(&self, command: &mut std::process::Command) {
        for (key, value) in &self.edits {
            if let Some(value) = value {
                command.env(key, value);
            } else {
                command.env_remove(key);
            }
        }
    }

    pub(crate) fn temp_dir(&self) -> PathBuf {
        match self.edits.get("TMPDIR") {
            Some(Some(dir)) => PathBuf::from(dir),
            Some(None) => PathBuf::from("/tmp"),
            None => std::env::temp_dir(),
        }
    }

    pub(crate) fn home_dir(&self) -> io::Result<PathBuf> {
        match self.edits.get("HOME") {
            Some(value) => value.as_ref().map(PathBuf::from),
            None => std::env::home_dir(),
        }
        .ok_or_else(|| ErrorKind::NotFound.into())
    }

    /// Encode key NUL value NUL pairs directly into the caller's bounded buffer.
    pub(crate) fn write_vars(&self, out: &mut [u8]) -> io::Result<usize> {
        let mut used = 0;
        let mut append = |s: &str| -> io::Result<()> {
            let rest = &mut out[used..];
            if rest.len() <= s.len() {
                return Err(ErrorKind::OutOfMemory.into());
            }
            rest[..s.len()].copy_from_slice(s.as_bytes());
            rest[s.len()] = 0;
            used += s.len() + 1;
            Ok(())
        };
        for (k, v) in std::env::vars_os() {
            let k = k.to_str().ok_or(ErrorKind::InvalidData)?;
            if !self.edits.contains_key(k) {
                append(k)?;
                append(v.to_str().ok_or(ErrorKind::InvalidData)?)?;
            }
        }
        for (k, v) in &self.edits {
            if let Some(v) = v {
                append(k)?;
                append(v)?;
            }
        }
        Ok(used)
    }
}
