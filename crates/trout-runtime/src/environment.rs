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
    // Keep the spelling of the most recent edit for vars() and child commands.
    fn edited_key<'a>(&'a self, key: &'a str) -> &'a str {
        #[cfg(windows)]
        if let Some(name) = self
            .edits
            .keys()
            .find(|name| name.eq_ignore_ascii_case(key))
        {
            return name;
        }
        key
    }

    fn edit(&mut self, name: String, value: Option<String>) {
        #[cfg(windows)]
        self.edits.retain(|k, _| !k.eq_ignore_ascii_case(&name));
        self.edits.insert(name, value);
    }

    pub(crate) fn stage_key(&mut self, bytes: &[u8]) {
        self.staged_key = key(bytes).ok().map(str::to_owned);
    }

    pub(crate) fn set(&mut self, bytes: &[u8]) -> io::Result<()> {
        let key = self.staged_key.take().ok_or(ErrorKind::InvalidInput)?;
        let value = std::str::from_utf8(bytes)
            .ok()
            .filter(|v| !v.contains('\0'))
            .ok_or(ErrorKind::InvalidInput)?;
        self.edit(key, Some(value.to_owned()));
        Ok(())
    }

    pub(crate) fn remove(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.edit(key(bytes)?.to_owned(), None);
        Ok(())
    }

    pub(crate) fn get(&self, key: &str) -> Option<OsString> {
        match self.edits.get(self.edited_key(key)) {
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
        #[cfg(windows)]
        {
            for name in ["TMP", "TEMP", "USERPROFILE", "SystemRoot"] {
                if let Some(path) = self.get(name).filter(|v| !v.is_empty()) {
                    return PathBuf::from(path);
                }
            }
            std::env::temp_dir()
        }
        #[cfg(not(windows))]
        match self.edits.get("TMPDIR") {
            Some(Some(dir)) => PathBuf::from(dir),
            Some(None) => PathBuf::from("/tmp"),
            None => std::env::temp_dir(),
        }
    }

    pub(crate) fn home_dir(&self) -> io::Result<PathBuf> {
        let name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
        match self.edits.get(self.edited_key(name)) {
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
            if !self.edits.contains_key(self.edited_key(k)) {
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
