//! Static-file transports: plain HTTPS GET via `curl`, or a local directory mirror.

use crate::error::{ErrorKind, Result, err};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

/// Largest document or blob a transport will accept.
pub const DEFAULT_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// HTTP cache validators recorded per origin.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Validators {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

impl Validators {
    pub fn is_empty(&self) -> bool {
        self.etag.is_none() && self.last_modified.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fetched {
    Body {
        bytes: Vec<u8>,
        validators: Validators,
    },
    NotModified,
    NotFound,
}

/// A source of registry files. Paths are relative to the registry base.
pub trait Transport {
    /// A stable label for this origin, used to key cache validators.
    fn origin(&self) -> String;
    fn get(&self, path: &str, cached: Option<&Validators>) -> Result<Fetched>;
    /// Fetches an absolute URL (used for authenticated blob routes).
    fn get_url(&self, url: &str) -> Result<Fetched>;
}

/// Accepts only relative paths of safe segments, so a path can never escape the base.
pub fn validate_path(path: &str) -> Result<()> {
    let ok = !path.is_empty()
        && path.split('/').all(|seg| {
            !seg.is_empty()
                && seg != "."
                && seg != ".."
                && seg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        });
    if ok {
        Ok(())
    } else {
        err(
            ErrorKind::Transport,
            format!("unsafe registry path `{path}`"),
        )
    }
}

/// A local directory holding a copy of the registry files (tests, file mirrors, vendoring).
#[derive(Debug, Clone)]
pub struct DirTransport {
    root: PathBuf,
}

impl DirTransport {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn read(&self, file: &Path) -> Result<Fetched> {
        match std::fs::read(file) {
            Ok(bytes) => {
                let etag = format!("\"{}\"", trout_kernel::sha256_hex(&bytes));
                Ok(Fetched::Body {
                    bytes,
                    validators: Validators {
                        etag: Some(etag),
                        last_modified: None,
                    },
                })
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Fetched::NotFound),
            Err(e) => err(ErrorKind::Transport, format!("{}: {e}", file.display())),
        }
    }
}

impl Transport for DirTransport {
    fn origin(&self) -> String {
        format!("file://{}", self.root.display())
    }

    fn get(&self, path: &str, cached: Option<&Validators>) -> Result<Fetched> {
        validate_path(path)?;
        let got = self.read(&self.root.join(path))?;
        if let (Fetched::Body { validators, .. }, Some(c)) = (&got, cached)
            && c.etag.is_some()
            && c.etag == validators.etag
        {
            return Ok(Fetched::NotModified);
        }
        Ok(got)
    }

    fn get_url(&self, url: &str) -> Result<Fetched> {
        err(
            ErrorKind::Transport,
            format!("directory mirror cannot fetch absolute URL `{url}`"),
        )
    }
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// HTTPS-only transport using the system `curl`, matching `trout setup cvc5`.
#[derive(Debug, Clone)]
pub struct CurlTransport {
    base_url: String,
    curl: PathBuf,
    max_bytes: u64,
}

impl CurlTransport {
    /// `base_url` must start with `https://`; a trailing `/` is added if missing.
    pub fn new(base_url: &str) -> Result<Self> {
        if !base_url.starts_with("https://") {
            return err(
                ErrorKind::Transport,
                format!("registry URL `{base_url}` must use https://"),
            );
        }
        let mut base = base_url.to_string();
        if !base.ends_with('/') {
            base.push('/');
        }
        Ok(Self {
            base_url: base,
            curl: PathBuf::from("curl"),
            max_bytes: DEFAULT_MAX_BYTES,
        })
    }

    pub fn with_curl(mut self, curl: impl Into<PathBuf>) -> Self {
        self.curl = curl.into();
        self
    }

    pub fn with_max_bytes(mut self, max: u64) -> Self {
        self.max_bytes = max;
        self
    }

    /// The arguments passed to `curl` for one request.
    pub fn curl_args(
        &self,
        url: &str,
        cached: Option<&Validators>,
        header_out: &Path,
        body_out: &Path,
    ) -> Vec<String> {
        let mut args: Vec<String> = [
            "--silent",
            "--show-error",
            "--location",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--tlsv1.2",
            "--max-redirs",
            "5",
            "--max-time",
            "120",
            "--max-filesize",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        args.push(self.max_bytes.to_string());
        args.extend(["--dump-header".into(), header_out.display().to_string()]);
        args.extend(["--output".into(), body_out.display().to_string()]);
        args.extend(["--write-out".into(), "%{http_code}".into()]);
        if let Some(v) = cached {
            if let Some(e) = &v.etag {
                args.extend(["--header".into(), format!("If-None-Match: {e}")]);
            }
            if let Some(m) = &v.last_modified {
                args.extend(["--header".into(), format!("If-Modified-Since: {m}")]);
            }
        }
        args.push(url.to_string());
        args
    }

    fn request(&self, url: &str, cached: Option<&Validators>) -> Result<Fetched> {
        if !url.starts_with("https://") {
            return err(
                ErrorKind::Transport,
                format!("refusing non-https URL `{url}`"),
            );
        }
        let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = std::env::temp_dir();
        let stem = format!("trout-registry-{}-{n}", std::process::id());
        let header_out = tmp.join(format!("{stem}.headers"));
        let body_out = tmp.join(format!("{stem}.body"));
        let out = Command::new(&self.curl)
            .args(self.curl_args(url, cached, &header_out, &body_out))
            .output();
        let headers = std::fs::read_to_string(&header_out).unwrap_or_default();
        let body = std::fs::read(&body_out).unwrap_or_default();
        let _ = std::fs::remove_file(&header_out);
        let _ = std::fs::remove_file(&body_out);
        let out = match out {
            Ok(o) => o,
            Err(e) => return err(ErrorKind::Transport, format!("failed to run curl: {e}")),
        };
        let code = String::from_utf8_lossy(&out.stdout).trim().to_string();
        interpret_response(
            url,
            &code,
            &headers,
            body,
            out.status.success(),
            &String::from_utf8_lossy(&out.stderr),
            self.max_bytes,
        )
    }
}

/// Maps a finished curl invocation to a fetch result.
pub fn interpret_response(
    url: &str,
    code: &str,
    headers: &str,
    body: Vec<u8>,
    curl_ok: bool,
    stderr: &str,
    max_bytes: u64,
) -> Result<Fetched> {
    if !curl_ok {
        return err(
            ErrorKind::Transport,
            format!("GET {url} failed: {}", stderr.trim()),
        );
    }
    match code {
        "200" => {
            if body.len() as u64 > max_bytes {
                return err(
                    ErrorKind::Transport,
                    format!("GET {url}: response exceeds {max_bytes} bytes"),
                );
            }
            Ok(Fetched::Body {
                bytes: body,
                validators: parse_validators(headers),
            })
        }
        "304" => Ok(Fetched::NotModified),
        "404" | "410" => Ok(Fetched::NotFound),
        other => err(ErrorKind::Transport, format!("GET {url}: HTTP {other}")),
    }
}

/// Extracts ETag and Last-Modified from the final response block of a header dump.
pub fn parse_validators(headers: &str) -> Validators {
    let last_block = headers
        .split("\r\n\r\n")
        .flat_map(|b| b.split("\n\n"))
        .filter(|b| !b.trim().is_empty())
        .last()
        .unwrap_or("");
    let mut v = Validators::default();
    for line in last_block.lines() {
        if let Some((k, val)) = line.split_once(':') {
            let val = val.trim().to_string();
            match k.trim().to_ascii_lowercase().as_str() {
                "etag" => v.etag = Some(val),
                "last-modified" => v.last_modified = Some(val),
                _ => {}
            }
        }
    }
    v
}

impl Transport for CurlTransport {
    fn origin(&self) -> String {
        self.base_url.clone()
    }

    fn get(&self, path: &str, cached: Option<&Validators>) -> Result<Fetched> {
        validate_path(path)?;
        self.request(&format!("{}{path}", self.base_url), cached)
    }

    fn get_url(&self, url: &str) -> Result<Fetched> {
        self.request(url, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_validation() {
        for ok in [
            "registry.json",
            "index/tr/ou/trout-http.json",
            "blobs/sha256/ab/abcd",
        ] {
            assert!(validate_path(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "/etc/passwd",
            "a/../b",
            "a//b",
            "./x",
            "a/b?c",
            "a\\b",
            "a/%2e%2e",
        ] {
            assert!(validate_path(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn dir_transport_conditional_get() {
        let dir = std::env::temp_dir().join(format!("trout-reg-dir-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("a")).unwrap();
        std::fs::write(dir.join("a/x.json"), b"one").unwrap();
        let t = DirTransport::new(&dir);
        assert!(t.origin().starts_with("file://"));
        let Fetched::Body { bytes, validators } = t.get("a/x.json", None).unwrap() else {
            panic!("expected body");
        };
        assert_eq!(bytes, b"one");
        assert_eq!(
            t.get("a/x.json", Some(&validators)).unwrap(),
            Fetched::NotModified
        );
        std::fs::write(dir.join("a/x.json"), b"two").unwrap();
        assert!(matches!(
            t.get("a/x.json", Some(&validators)).unwrap(),
            Fetched::Body { .. }
        ));
        assert_eq!(t.get("a/missing.json", None).unwrap(), Fetched::NotFound);
        assert!(t.get("../x", None).is_err());
        assert!(t.get_url("https://example.com/x").is_err());
        assert!(t.get("a", None).is_err()); // a directory, not a file
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn curl_transport_args_and_responses() {
        assert!(CurlTransport::new("http://insecure.example").is_err());
        let t = CurlTransport::new("https://registry.example/trout")
            .unwrap()
            .with_max_bytes(10)
            .with_curl("curl");
        assert_eq!(t.origin(), "https://registry.example/trout/");
        let v = Validators {
            etag: Some("\"abc\"".into()),
            last_modified: Some("Tue, 22 Dec 2026 00:00:00 GMT".into()),
        };
        let args = t.curl_args(
            "https://registry.example/trout/x",
            Some(&v),
            Path::new("/h"),
            Path::new("/b"),
        );
        let joined = args.join(" ");
        assert!(joined.contains("--proto =https"));
        assert!(joined.contains("--proto-redir =https"));
        assert!(joined.contains("--max-filesize 10"));
        assert!(joined.contains("If-None-Match: \"abc\""));
        assert!(joined.contains("If-Modified-Since: Tue"));
        assert!(t.get("../x", None).is_err());
        assert!(t.get_url("http://x").is_err());

        let headers = "HTTP/1.1 302 Found\r\nLocation: x\r\n\r\nHTTP/2 200\r\nETag: \"e1\"\r\nlast-modified: M\r\n\r\n";
        let r = interpret_response("u", "200", headers, b"body".to_vec(), true, "", 10).unwrap();
        assert_eq!(
            r,
            Fetched::Body {
                bytes: b"body".to_vec(),
                validators: Validators {
                    etag: Some("\"e1\"".into()),
                    last_modified: Some("M".into())
                }
            }
        );
        assert_eq!(
            interpret_response("u", "304", "", vec![], true, "", 10).unwrap(),
            Fetched::NotModified
        );
        assert_eq!(
            interpret_response("u", "404", "", vec![], true, "", 10).unwrap(),
            Fetched::NotFound
        );
        assert!(interpret_response("u", "500", "", vec![], true, "", 10).is_err());
        assert!(interpret_response("u", "200", "", vec![0; 11], true, "", 10).is_err());
        assert!(interpret_response("u", "", "", vec![], false, "boom", 10).is_err());
        assert!(parse_validators("").is_empty());
    }

    #[test]
    fn curl_missing_binary_is_a_transport_error() {
        let t = CurlTransport::new("https://registry.example")
            .unwrap()
            .with_curl("/nonexistent/curl-binary");
        let e = t.get("registry.json", None).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Transport);
    }
}
