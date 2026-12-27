use rustls::pki_types::{CertificateDer, pem::PemObject};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use trout_kernel::JsonVal;
use trout_lsp::json_rpc::parse_json;

const CA_PEM: &[u8] = include_bytes!("fixtures/tls/ca.pem");
const TLS_TIMEOUT: Duration = Duration::from_secs(20);

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn std_path() -> PathBuf {
    repo_root().join("std")
}

fn trout_bin() -> &'static str {
    env!("CARGO_BIN_EXE_trout")
}

fn temp_dir(label: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "trout_std_url_http_{label}_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

const URL_SUITE: &str = r#"use std::net
use std::url

fn check_join(base: url::Url, reference: Str, expected: Str) -> bool {
    pool p = StackPool::fixed(4096)
    let resolved = match base.join(mut p, reference) {
        Ok(u) => u,
        Err(_) => return false,
    }
    let formatted = match resolved.format(mut p) {
        Ok(s) => s,
        Err(_) => return false,
    }
    formatted.eq(expected)
}

fn main() -> i64 {
    pool p = StackPool::fixed(65536)

    // 1. Full component extraction + normalization
    let u = match url::parse(mut p, "HTTP://user:pass@Example.ORG:8080/a/b?k=v&x=1#sec") {
        Ok(v) => v,
        Err(_) => return 1,
    }
    if !u.scheme.eq("http") || !u.has_authority { return 2 }
    if !match u.username() { Some(s) => s.eq("user"), None => false } { return 3 }
    if !match u.password() { Some(s) => s.eq("pass"), None => false } { return 4 }
    if !match u.host { Some(url::RegName(h)) => h.eq("example.org"), _ => false } { return 5 }
    if !match u.port { Some(port) => port == (8080 as u16), None => false } { return 6 }
    if !u.path.eq("/a/b") { return 7 }
    if !match u.query { Some(q) => q.eq("k=v&x=1"), None => false } { return 8 }
    if !match u.fragment { Some(f) => f.eq("sec"), None => false } { return 9 }
    if !match u.request_target(mut p) { Ok(t) => t.eq("/a/b?k=v&x=1"), Err(_) => false } { return 10 }
    if !match u.host_header(mut p) { Ok(Some(h)) => h.eq("example.org:8080"), _ => false } { return 11 }

    // Default ports & empty port
    let u_empty_port = match url::parse(mut p, "https://api.example.com:/v1") {
        Ok(v) => v,
        Err(_) => return 12,
    }
    if !match u_empty_port.port { None => true, Some(_) => false } { return 13 }
    if !match u_empty_port.effective_port() { Some(port) => port == (443 as u16), None => false } { return 14 }

    // IPv4 + bracketed IPv6 + IPv4-mapped IPv6
    let v4 = match url::parse(mut p, "http://192.0.2.10:80/") { Ok(v) => v, Err(_) => return 15 }
    if !match v4.host { Some(url::Ipv4(ip)) => ip.eq(net::ipv4(192 as u8, 0 as u8, 2 as u8, 10 as u8)), _ => false } { return 16 }
    if !match v4.host_header(mut p) { Ok(Some(h)) => h.eq("192.0.2.10"), _ => false } { return 17 }

    let v6 = match url::parse(mut p, "https://[::1]:443/ping") { Ok(v) => v, Err(_) => return 18 }
    if !match v6.host { Some(url::Ipv6(ip)) => ip.eq(net::ipv6_localhost()), _ => false } { return 19 }
    if !match v6.host_str(mut p) { Ok(Some(h)) => h.eq("::1"), _ => false } { return 20 }
    if !match v6.host_header(mut p) { Ok(Some(h)) => h.eq("[::1]"), _ => false } { return 21 }

    let v6_mapped = match url::parse(mut p, "http://[::ffff:127.0.0.1]:9000/x") { Ok(v) => v, Err(_) => return 22 }
    if !match v6_mapped.format(mut p) { Ok(s) => s.eq("http://[::ffff:127.0.0.1]:9000/x"), Err(_) => false } { return 23 }

    // RFC 3986 dot-segment normalization & relative resolution
    if !match url::remove_dot_segments(mut p, "/a/b/c/./../../g") { Ok(s) => s.eq("/a/g"), Err(_) => false } { return 24 }
    if !match url::remove_dot_segments(mut p, "mid/content=5/../6") { Ok(s) => s.eq("mid/6"), Err(_) => false } { return 25 }
    let base = match url::parse(mut p, "http://a/b/c/d;p?q") { Ok(v) => v, Err(_) => return 26 }
    if !check_join(base, "../../../g", "http://a/g") { return 27 }
    if !check_join(base, "./../g", "http://a/b/g") { return 28 }
    if !check_join(base, "//host.test/p?k=1", "http://host.test/p?k=1") { return 29 }
    if !check_join(base, "?onlyquery", "http://a/b/c/d;p?onlyquery") { return 30 }

    // Strict percent-encoding/decoding & form query codecs
    let enc = match url::percent_encode(mut p, "a b/c?d#e%f+g~h-i_j.k") { Ok(s) => s, Err(_) => return 31 }
    if !enc.eq("a%20b%2Fc%3Fd%23e%25f%2Bg~h-i_j.k") { return 32 }
    let dec_s = match url::percent_decode(mut p, enc) { Ok(s) => s, Err(_) => return 33 }
    if !dec_s.eq("a b/c?d#e%f+g~h-i_j.k") { return 34 }

    let raw_dec = match url::percent_decode_bytes(mut p, "%00%FF%41") { Ok(b) => b, Err(_) => return 35 }
    if raw_dec.len != 3 || core::octet(raw_dec, 0) != 0 || core::octet(raw_dec, 1) != 255 || core::octet(raw_dec, 2) != 65 { return 36 }
    if !match url::percent_decode(mut p, "%00%FF") { Err(url::InvalidUtf8) => true, _ => false } { return 37 }
    if !match url::percent_decode(mut p, "abc%2") { Err(url::InvalidPercentEncoding) => true, _ => false } { return 38 }
    if !match url::percent_decode(mut p, "abc%GG") { Err(url::InvalidPercentEncoding) => true, _ => false } { return 39 }

    let q_u = match url::parse(mut p, "https://example.com/search?q=trout+lang&tag=a%3Db&empty=&flag&&k=1") { Ok(v) => v, Err(_) => return 40 }
    let pairs = match q_u.query_pairs(mut p) { Ok(v) => v, Err(_) => return 41 }
    if pairs.len != 5 { return 42 }
    if !match q_u.query_get(mut p, "q") { Ok(Some(v)) => v.eq("trout lang"), _ => false } { return 43 }
    if !match q_u.query_get(mut p, "tag") { Ok(Some(v)) => v.eq("a=b"), _ => false } { return 44 }
    let re_encoded = match url::form_encode(mut p, pairs) { Ok(s) => s, Err(_) => return 45 }
    if !re_encoded.eq("q=trout+lang&tag=a%3Db&empty=&flag=&k=1") { return 46 }

    // Negative parse & pool-full tests
    if !match url::parse(mut p, "http://[not-ipv6]/") { Err(url::InvalidIpv6) => true, _ => false } { return 47 }
    if !match url::parse(mut p, "http://example.com:65536/") { Err(url::InvalidPort) => true, _ => false } { return 48 }
    if !match url::parse(mut p, "http://example.com/a\r\nb") { Err(url::InvalidPath) => true, _ => false } { return 49 }
    pool tiny = StackPool::fixed(8)
    if !match url::parse(mut tiny, "https://example.com/some/very/long/path/that/overflows") { Err(url::UrlPoolFull) => true, _ => false } { return 50 }
    0
}
"#;

const HTTP_CODEC_SUITE: &str = r#"use std::bytes
use std::http

fn must_bytes(mut p: @stack, s: Str) -> Bytes @p ! Alloc(p) {
    match Bytes::from_str(mut p, s) {
        Ok(b) => b,
        Err(_) => {
            assert(false)
            match Bytes::try_alloc(mut p, 0, 0) {
                Ok(e) => e,
                Err(_) => {
                    assert(false)
                    must_bytes(mut p, "")
                },
            }
        },
    }
}

fn main() -> i64 {
    pool p = StackPool::fixed(131072)
    let lim = http::default_limits()

    // 1. Response parsing: HEAD & 204 ignore Content-Length body
    let head_resp_wire = must_bytes(mut p, "HTTP/1.1 200 OK\r\nContent-Length: 999\r\nX-Tag: v1\r\n\r\n")
    let (head_resp, head_n) = match http::parse_response(mut p, head_resp_wire, http::Head, lim) {
        Ok(v) => v,
        Err(_) => return 1,
    }
    if head_n != head_resp_wire.len || head_resp.body.len != 0 || head_resp.status.code != (200 as u16) { return 2 }

    let no_content_wire = must_bytes(mut p, "HTTP/1.1 204 No Content\r\nX-Id: 7\r\n\r\n")
    let (nc_resp, nc_n) = match http::parse_response(mut p, no_content_wire, http::Get, lim) {
        Ok(v) => v,
        Err(_) => return 3,
    }
    if nc_n != no_content_wire.len || nc_resp.body.len != 0 || nc_resp.status.code != (204 as u16) { return 4 }

    // 2. Identical duplicate Content-Length is accepted; conflicting CL is rejected
    let dup_same = must_bytes(mut p, "POST /ok HTTP/1.1\r\nHost: x\r\nContent-Length: 3\r\nContent-Length: 3\r\n\r\nabc")
    let (r_same, n_same) = match http::parse_request(mut p, dup_same, lim) {
        Ok(v) => v,
        Err(_) => return 5,
    }
    if n_same != dup_same.len || !match r_same.body_str(mut p) { Ok(s) => s.eq("abc"), Err(_) => false } { return 6 }

    let comma_conflict = must_bytes(mut p, "POST /bad HTTP/1.1\r\nHost: x\r\nContent-Length: 3, 4\r\n\r\nabcd")
    if !match http::parse_request(mut p, comma_conflict, lim) { Err(http::ConflictingFraming) => true, _ => false } { return 7 }

    // 3. Request smuggling vectors
    let cl_te = must_bytes(mut p, "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n")
    if !match http::parse_request(mut p, cl_te, lim) { Err(http::ConflictingFraming) => true, _ => false } { return 8 }

    let double_chunked = must_bytes(mut p, "POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked, chunked\r\n\r\n0\r\n\r\n")
    if !match http::parse_request(mut p, double_chunked, lim) { Err(http::ConflictingFraming) => true, _ => false } { return 9 }

    let unknown_te = must_bytes(mut p, "POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: gzip\r\n\r\n")
    if !match http::parse_request(mut p, unknown_te, lim) { Err(http::UnsupportedTransferEncoding) => true, _ => false } { return 10 }

    let obs_fold = must_bytes(mut p, "GET / HTTP/1.1\r\nHost: x\r\n folded: value\r\n\r\n")
    if !match http::parse_request(mut p, obs_fold, lim) { Err(http::InvalidHeaderName) => true, _ => false } { return 11 }

    let multi_host = must_bytes(mut p, "GET / HTTP/1.1\r\nHost: a\r\nHost: b\r\n\r\n")
    if !match http::parse_request(mut p, multi_host, lim) { Err(http::MultipleHostHeaders) => true, _ => false } { return 12 }

    let bare_cr = must_bytes(mut p, "GET / HTTP/1.1\rHost: a\r\n\r\n")
    if !match http::parse_request(mut p, bare_cr, lim) { Err(http::HeaderInjection) => true, _ => false } { return 13 }

    // Injection via builders & serializer
    if !match http::request_new(mut p, http::Get, "/bad\r\nInjected: 1") { Err(http::HeaderInjection) => true, _ => false } { return 14 }
    let mut bad_h = match http::headers(mut p, 4) { Ok(h) => h, Err(_) => return 15 }
    if !match bad_h.set("X-Bad\nName", "val") { Err(http::HeaderInjection) => true, _ => false } { return 16 }
    if !match bad_h.set("X-Good", "val\nInjected: 1") { Err(http::HeaderInjection) => true, _ => false } { return 17 }

    // 4. Chunked body serialization + decoding + size limit enforcement
    let c1 = must_bytes(mut p, "Hello, ")
    let c2 = must_bytes(mut p, "Trout HTTP/1.1!")
    let chunks: Slice[Bytes] = [c1, c2]
    let chunked_wire = match http::serialize_chunked_body(mut p, chunks) { Ok(b) => b, Err(_) => return 18 }
    let (decoded_chunks, consumed_chunks) = match http::decode_chunked_body(mut p, chunked_wire, 1024) { Ok(v) => v, Err(_) => return 19 }
    if consumed_chunks != chunked_wire.len || !bytes::equal(decoded_chunks, must_bytes(mut p, "Hello, Trout HTTP/1.1!")) { return 20 }
    if !match http::decode_chunked_body(mut p, chunked_wire, 10) { Err(http::BodyTooLarge) => true, _ => false } { return 21 }

    // 5. Pipelined requests in one buffer return exact consumed offsets
    let piped = must_bytes(mut p, "GET /one HTTP/1.1\r\nHost: a\r\n\r\nGET /two HTTP/1.1\r\nHost: a\r\n\r\n")
    let (p1, n1) = match http::parse_request(mut p, piped, lim) { Ok(v) => v, Err(_) => return 22 }
    if !p1.target.eq("/one") { return 23 }
    let tail = match bytes::slice(piped, n1, piped.len) { Some(v) => v, None => return 24 }
    let (p2, n2) = match http::parse_request(mut p, tail, lim) { Ok(v) => v, Err(_) => return 25 }
    if !p2.target.eq("/two") || n1 + n2 != piped.len { return 26 }

    // 6. Content-Encoding integration with std::compress (gzip, deflate, zstd, br)
    let text = must_bytes(mut p, "Repeatable HTTP body content for compression codecs. Repeatable HTTP body content for compression codecs.")
    let r_plain = match http::response_bytes(mut p, http::status_ok(), "text/plain", text) { Ok(r) => r, Err(_) => return 27 }
    let encodings: Slice[Str] = ["gzip", "deflate", "zstd", "br"]
    for i in 0..encodings.len {
        let enc = match core::get(encodings, i) { Some(e) => e, None => return 28 }
        let encoded_resp = match r_plain.encode_body(mut p, enc) { Ok(r) => r, Err(_) => return 29 + i }
        let decoded = match encoded_resp.decoded_body(mut p, 4096) { Ok(b) => b, Err(_) => return 40 + i }
        if !bytes::equal(decoded, text) { return 50 + i }
    }
    0
}
"#;

const SIM_LOOPBACK_SUITE: &str = r#"use std::bytes
use std::channel
use std::clock
use std::fmt
use std::http
use std::net

struct SimApp {
    count: i64,
}

impl http::Handler for SimApp {
    pub fn handle(mut self, mut p: @stack, r: http::Request) -> Result[http::Response, http::HttpError] @p ! Alloc(p) {
        self.count += 1
        if r.target.eq("/redir-loop") {
            let mut resp = http::response_new(mut p, http::status_found())?
            let _ = resp.headers.set("Location", "/redir-loop")?
            return Ok(resp)
        }
        if r.target.eq("/post-redir") {
            let mut resp = http::response_new(mut p, http::status_see_other())?
            let _ = resp.headers.set("Location", "/after-post")?
            return Ok(resp)
        }
        if r.target.eq("/after-post") {
            let ct_present = r.headers.contains("Content-Type")
            if r.method.eq(http::Get) && r.body.len == 0 && !ct_present {
                return http::response_text(mut p, http::status_ok(), "redirected-to-get")
            }
            return http::response_text(mut p, http::status_bad_request(), "bad-redirect")
        }
        if r.target.eq("/gzip") {
            let base = http::response_text(mut p, http::status_ok(), "compressed-response-payload-for-sim-test")?
            return base.encode_body(mut p, "gzip")
        }
        if r.target.eq("/chunked-reply") {
            let mut resp = http::response_text(mut p, http::status_ok(), "streamed-chunked-response-body")?
            let _ = resp.headers.set("Transfer-Encoding", "chunked")?
            return Ok(resp)
        }
        if r.target.eq("/echo") {
            return http::response_bytes(mut p, http::status_ok(), "application/octet-stream", r.body)
        }
        http::response_text(mut p, http::status_not_found(), "missing")
    }
}

fn srv_task(move listener: net::TcpListener, stop: channel::Channel[bool]) -> Result[i64, http::HttpError] ! Async, Net, Clock {
    let mut cfg = http::default_server_config()
    cfg.accept_poll_ms = 5
    cfg.read_timeout_ms = 40
    cfg.write_timeout_ms = 500
    cfg.limits = http::Limits {
        max_headers: 16,
        max_header_bytes: 512,
        max_line_bytes: 256,
        max_body_bytes: 64,
    }
    let srv = http::server(cfg)
    srv.serve_tcp[SimApp](move listener, stop, SimApp { count: 0 }).await
}

fn send_raw_and_check_status(addr: Str, raw: Str, expected: u16, pause_ms: i64) -> Result[bool, http::HttpError] ! Async, Net, Clock {
    pool p = StackPool::fixed(16384)
    let mut stream = match net::connect(mut p, addr, 500).await {
        Ok(s) => s,
        Err(e) => return Err(http::NetworkError(e)),
    }
    let wire = match Bytes::from_str(mut p, raw) {
        Ok(b) => b,
        Err(_) => {
            let _ = stream.close()
            return Err(http::HttpPoolFull)
        },
    }
    let _ = match stream.send_all(wire, 500).await {
        Ok(n) => n,
        Err(e) => {
            let _ = stream.close()
            return Err(http::NetworkError(e))
        },
    }
    if pause_ms > 0 {
        match clock::duration_ms(pause_ms) {
            Some(d) => {
                let _ = clock::sleep(d).await
            },
            None => {
            },
        }
    }
    let mut cbuf = http::conn_buf(mut p, 4096, http::default_limits())?
    let resp = http::read_response_tcp(mut p, mut stream, mut cbuf, http::Get, 500).await?
    let _ = stream.close()
    Ok(resp.status.code == expected)
}

fn cli_task(addr: Str, port_str: Str, stop_in: channel::Channel[bool]) -> Result[bool, http::HttpError] ! Async, Net, Clock {
    let mut stop = stop_in
    pool p = StackPool::fixed(262144)

    // 1-3. DNS mock + 303 POST->GET redirect, bounded redirect loop, and gzip auto-decompression
    let _ = match net::sim_dns_set("service.sim", net::IpV4(net::ipv4_localhost())) {
        Ok(_) => true,
        Err(e) => return Err(http::NetworkError(e)),
    }
    let base_a = match fmt::concat(mut p, "http://service.sim:", port_str) {
        Ok(s) => s,
        Err(_) => return Err(http::HttpPoolFull),
    }
    let body0 = match Bytes::from_str(mut p, "form=data") {
        Ok(b) => b,
        Err(_) => return Err(http::HttpPoolFull),
    }
    let empty_b = match Bytes::try_alloc(mut p, 0, 0) { Ok(b) => b, Err(_) => return Err(http::HttpPoolFull) }
    for step in 0..3 {
        let mut cfg = http::default_client_config()
        let path = if step == 0 {
            "/post-redir"
        } else if step == 1 {
            cfg.max_redirects = 2
            "/redir-loop"
        } else {
            cfg.auto_decompress = true
            "/gzip"
        }
        let target_url = match fmt::concat(mut p, base_a, path) {
            Ok(s) => s,
            Err(_) => return Err(http::HttpPoolFull),
        }
        let method = if step == 0 { http::Post } else { http::Get }
        let body = if step == 0 { body0 } else { empty_b }
        let extra = if step == 0 {
            let mut h = http::headers(mut p, 4)?
            let _ = h.set("Content-Type", "application/x-www-form-urlencoded")?
            Some(h)
        } else {
            None
        }
        let res = http::request_plain(mut p, cfg, method, target_url, extra, body).await
        if step == 0 {
            let r_post = res?
            let s_post = r_post.body_str(mut p)?
            if r_post.status.code != (200 as u16) || !s_post.eq("redirected-to-get") {
                let _ = stop.close()
                return Ok(false)
            }
        } else if step == 1 {
            let too_many = match res {
                Err(http::TooManyRedirects) => true,
                _ => false,
            }
            if !too_many {
                let _ = stop.close()
                return Ok(false)
            }
        } else {
            let r_gz = res?
            let s_gz = r_gz.body_str(mut p)?
            if !s_gz.eq("compressed-response-payload-for-sim-test") {
                let _ = stop.close()
                return Ok(false)
            }
        }
    }

    // 4. Streaming chunked request + streaming chunked response read in 5-byte chunks
    let mut stream = match net::connect(mut p, addr, 500).await {
        Ok(s) => s,
        Err(e) => return Err(http::NetworkError(e)),
    }
    let mut cbuf = http::conn_buf(mut p, 4096, http::default_limits())?
    let mut hdrs = http::headers(mut p, 8)?
    let _ = hdrs.set("Host", addr)?
    let _ = http::write_request_head_tcp(mut stream, http::Post, "/echo", hdrs, 0, true, 500).await?
    let p_a = match Bytes::from_str(mut p, "stream-") { Ok(b) => b, Err(_) => return Err(http::HttpPoolFull) }
    let p_b = match Bytes::from_str(mut p, "chunks") { Ok(b) => b, Err(_) => return Err(http::HttpPoolFull) }
    for ci in 0..2 {
        let ch = if ci == 0 { p_a } else { p_b }
        let _ = http::write_body_chunk_tcp(mut stream, ch, 500).await?
    }
    let _ = http::finish_chunked_tcp(mut stream, 500).await?
    let echo_resp = http::read_response_tcp(mut p, mut stream, mut cbuf, http::Post, 500).await?
    let echo_s = echo_resp.body_str(mut p)?
    if !echo_s.eq("stream-chunks") {
        let _ = stream.close()
        let _ = stop.close()
        return Ok(false)
    }

    // Now request /chunked-reply on the SAME keep-alive connection and stream-read body in 5-byte pieces
    let mut hdrs2 = http::headers(mut p, 8)?
    let _ = hdrs2.set("Host", addr)?
    let _ = hdrs2.set("Connection", "close")?
    let _ = http::write_request_head_tcp(mut stream, http::Get, "/chunked-reply", hdrs2, 0, false, 500).await?
    let rhead = http::read_response_head_tcp(mut p, mut stream, mut cbuf, http::Get, 500).await?
    let mut reader = http::body_reader(rhead.framing, 1024)
    let mut piece = match Bytes::try_alloc(mut p, 5, 0) { Ok(b) => b, Err(_) => return Err(http::HttpPoolFull) }
    let mut acc = match fmt::writer(mut p, 64) { Ok(w) => w, Err(_) => return Err(http::HttpPoolFull) }
    while !reader.is_done() {
        let k = http::read_body_chunk_tcp(mut stream, mut cbuf, mut reader, mut piece, 500).await?
        if k > 0 {
            match bytes::slice(piece, 0, k) {
                Some(v) => {
                    let _ = acc.write_bytes(v)
                },
                None => {
                },
            }
        }
    }
    let _ = stream.close()
    let streamed_s = match acc.into_str() { Ok(s) => s, Err(_) => return Err(http::HttpPoolFull) }
    if !streamed_s.eq("streamed-chunked-response-body") {
        let _ = stop.close()
        return Ok(false)
    }

    // 5. Server structured error responses: 400 (smuggling), 413 (body too large), 431 (headers too large), 408 (timeout)
    let mut errors_ok = true
    for ei in 0..4 {
        let raw = if ei == 0 {
            "POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 4\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"
        } else if ei == 1 {
            "POST /echo HTTP/1.1\r\nHost: a\r\nContent-Length: 128\r\n\r\n"
        } else if ei == 2 {
            "GET / HTTP/1.1\r\nHost: a\r\nX-Big: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\r\n\r\n"
        } else {
            "GET /partial HTTP/1.1\r\nHost: a\r\n"
        }
        let exp = if ei == 0 {
            400 as u16
        } else if ei == 1 {
            413 as u16
        } else if ei == 2 {
            431 as u16
        } else {
            408 as u16
        }
        let pause = if ei == 3 { 60 } else { 0 }
        let matched = send_raw_and_check_status(addr, raw, exp, pause).await?
        if !matched {
            errors_ok = false
        }
    }

    let _ = stop.try_send(true)
    Ok(errors_ok)
}

@sim_test
fn sim_http_end_to_end_dns_streaming_compression_and_errors() ! Async, Net, Clock {
    pool p = StackPool::fixed(4096)
    let listener = match net::listen(mut p, "127.0.0.1:0") {
        Ok(l) => l,
        Err(_) => {
            assert(false)
            return
        },
    }
    let sa = match listener.local_socket_addr() {
        Ok(v) => v,
        Err(_) => {
            assert(false)
            return
        },
    }
    let addr = match sa.format(mut p) {
        Ok(s) => s,
        Err(_) => {
            assert(false)
            return
        },
    }
    let port_str = match fmt::format_u64(mut p, sa.port() as u64) {
        Ok(s) => s,
        Err(_) => {
            assert(false)
            return
        },
    }
    let stop_srv = match channel::bounded[bool](mut p, 1) {
        Ok(c) => c,
        Err(_) => {
            assert(false)
            return
        },
    }
    let stop_cli = stop_srv
    let mut tasks = TaskPool::fixed(2)
    let joined = async scope(mut tasks) |s| {
        let srv = s.spawn(srv_task(move listener, stop_srv))
        let cli = s.spawn(cli_task(addr, port_str, stop_cli))
        s.try_join(srv, cli).await
    }
    assert(match joined {
        Ok((served, ok)) => served >= 7 && ok,
        Err(_) => false,
    })
}
"#;

const NATIVE_TCP_LOOPBACK: &str = r#"use std::bytes
use std::channel
use std::fmt
use std::http
use std::net

struct NativeApp {
    tag: i64,
}

impl http::Handler for NativeApp {
    pub fn handle(mut self, mut p: @stack, r: http::Request) -> Result[http::Response, http::HttpError] @p ! Alloc(p) {
        if r.target.eq("/echo") {
            let mut resp = http::response_bytes(mut p, http::status_ok(), "text/plain", r.body)?
            let _ = resp.headers.set("X-Mode", "native-tcp")?
            return Ok(resp)
        }
        if r.target.eq("/gzip") {
            let base = http::response_text(mut p, http::status_ok(), "native-tcp-gzip-body-roundtrip")?
            return base.encode_body(mut p, "gzip")
        }
        http::response_text(mut p, http::status_ok(), "native-tcp-ok")
    }
}

fn srv_task(move listener: net::TcpListener, stop: channel::Channel[bool]) -> Result[i64, http::HttpError] ! Async, Net, Clock {
    let mut cfg = http::default_server_config()
    cfg.accept_poll_ms = 20
    let srv = http::server(cfg)
    srv.serve_tcp[NativeApp](move listener, stop, NativeApp { tag: 1 }).await
}

fn cli_task(addr: Str, stop_in: channel::Channel[bool]) -> Result[bool, http::HttpError] ! Async, Net, Clock {
    let mut stop = stop_in
    pool p = StackPool::fixed(65536)
    let base = match fmt::concat(mut p, "http://", addr) { Ok(s) => s, Err(_) => return Err(http::HttpPoolFull) }
    let payload = match Bytes::from_str(mut p, "hello-native-tcp") { Ok(b) => b, Err(_) => return Err(http::HttpPoolFull) }
    let empty_b = match Bytes::try_alloc(mut p, 0, 0) { Ok(b) => b, Err(_) => return Err(http::HttpPoolFull) }
    let mut all_ok = true
    for step in 0..3 {
        let mut cfg = http::default_client_config()
        let url_s = if step == 0 {
            base
        } else if step == 1 {
            match fmt::concat(mut p, base, "/echo") { Ok(s) => s, Err(_) => return Err(http::HttpPoolFull) }
        } else {
            cfg.auto_decompress = true
            match fmt::concat(mut p, base, "/gzip") { Ok(s) => s, Err(_) => return Err(http::HttpPoolFull) }
        }
        let method = if step == 1 { http::Post } else { http::Get }
        let body = if step == 1 { payload } else { empty_b }
        let r = http::request_plain(mut p, cfg, method, url_s, None, body).await?
        let s = r.body_str(mut p)?
        if step == 0 && (r.status.code != (200 as u16) || !s.eq("native-tcp-ok")) {
            all_ok = false
        } else if step == 1 && !s.eq("hello-native-tcp") {
            all_ok = false
        } else if step == 2 && !s.eq("native-tcp-gzip-body-roundtrip") {
            all_ok = false
        }
    }
    let _ = stop.try_send(true)
    Ok(all_ok)
}

fn main() -> i64 ! Async, Net, Clock {
    pool p = StackPool::fixed(4096)
    let listener = match net::listen(mut p, "127.0.0.1:0") {
        Ok(l) => l,
        Err(_) => return 1,
    }
    let sa = match listener.local_socket_addr() {
        Ok(v) => v,
        Err(_) => return 2,
    }
    let addr = match sa.format(mut p) {
        Ok(s) => s,
        Err(_) => return 3,
    }
    let stop_srv = match channel::bounded[bool](mut p, 1) {
        Ok(c) => c,
        Err(_) => return 4,
    }
    let stop_cli = stop_srv
    let mut tasks = TaskPool::fixed(2)
    let joined = async scope(mut tasks) |s| {
        let srv = s.spawn(srv_task(move listener, stop_srv))
        let cli = s.spawn(cli_task(addr, stop_cli))
        s.try_join(srv, cli).await
    }
    match joined {
        Ok((served, ok)) => {
            if served >= 3 && ok {
                0
            } else {
                5
            }
        },
        Err(_) => 6,
    }
}
"#;

const NATIVE_TLS_SERVER: &str = r#"use std::env
use std::fs
use std::http
use std::tls

struct HttpsApp {
    tag: i64,
}

impl http::Handler for HttpsApp {
    pub fn handle(mut self, mut p: @stack, r: http::Request) -> Result[http::Response, http::HttpError] @p ! Alloc(p) {
        if r.target.eq("/echo") {
            let mut resp = http::response_bytes(mut p, http::status_ok(), "text/plain", r.body)?
            let _ = resp.headers.set("X-Proto", "https-tls13")?
            return Ok(resp)
        }
        http::response_text(mut p, http::status_ok(), "hello-over-tls13")
    }
}

fn main() -> i64 ! Async, Net, Rand, Clock, FS, Env, IO {
    pool p = StackPool::fixed(65536)
    let args = match env::args(mut p, 4096) { Ok(a) => a, Err(_) => return 1 }
    if args.len < 4 { return 2 }
    let cert = match fs::read_file(mut p, args[1]) { Ok(b) => b, Err(_) => return 3 }
    let key = match fs::read_file(mut p, args[2]) { Ok(b) => b, Err(_) => return 4 }
    let mode = args[3]
    let mut listener = if mode.eq("mutual") {
        if args.len < 5 { return 5 }
        let client_ca = match fs::read_file(mut p, args[4]) { Ok(b) => b, Err(_) => return 6 }
        match tls::listen_mutual(mut p, "127.0.0.1:0", cert, key, client_ca, tls::RequireHybrid) {
            Ok(l) => l,
            Err(_) => return 7,
        }
    } else {
        match tls::listen_with_policy(mut p, "127.0.0.1:0", cert, key, tls::RequireHybrid) {
            Ok(l) => l,
            Err(_) => return 8,
        }
    }
    let mut abuf = match Bytes::try_alloc(mut p, 64, 0) { Ok(b) => b, Err(_) => return 9 }
    let n = match tls::listener_addr(listener, mut abuf) { Ok(v) => v, Err(_) => return 10 }
    let addr = match core::view(abuf, 0, n) { Some(v) => v, None => return 11 }
    println(addr)
    let srv = http::default_server()
    let served = match srv.serve_tls_once[HttpsApp](mut listener, 10000, HttpsApp { tag: 1 }).await {
        Ok(k) => k,
        Err(_) => {
            let _ = tls::close_listener(move listener)
            return 12
        },
    }
    let _ = tls::close_listener(move listener)
    if served >= 1 { 0 } else { 13 }
}
"#;

const NATIVE_TLS_CLIENT: &str = r#"use std::bytes
use std::env
use std::fmt
use std::fs
use std::http
use std::tls

fn main() -> i64 ! Async, Net, Rand, Clock, FS, Env {
    pool p = StackPool::fixed(131072)
    let args = match env::args(mut p, 4096) { Ok(a) => a, Err(_) => return 1 }
    if args.len < 4 { return 2 }
    let port_str = args[1]
    let root_der = match fs::read_file(mut p, args[2]) { Ok(b) => b, Err(_) => return 3 }
    let mode = args[3]
    let tls_cfg = if mode.eq("mutual") {
        if args.len < 6 { return 4 }
        let chain = match fs::read_file(mut p, args[4]) { Ok(b) => b, Err(_) => return 5 }
        let key = match fs::read_file(mut p, args[5]) { Ok(b) => b, Err(_) => return 6 }
        http::Mutual(root_der, chain, key, tls::RequireHybrid)
    } else {
        http::CustomRoot(root_der, tls::RequireHybrid)
    }
    let prefix = match fmt::concat(mut p, "https://localhost:", port_str) { Ok(s) => s, Err(_) => return 7 }
    let url = match fmt::concat(mut p, prefix, "/echo") { Ok(s) => s, Err(_) => return 8 }
    let payload = match Bytes::from_str(mut p, "secret-https-payload") { Ok(b) => b, Err(_) => return 9 }
    let resp = match http::request_with_root(mut p, http::default_client_config(), tls_cfg, http::Post, url, None, payload).await {
        Ok(r) => r,
        Err(_) => return 10,
    }
    if resp.status.code != (200 as u16) { return 11 }
    if !match resp.header("x-proto") { Some(v) => v.eq("https-tls13"), None => false } { return 12 }
    if !bytes::equal(resp.body, payload) { return 13 }
    0
}
"#;

fn run_trout_program(dir: &Path, name: &str, src: &str, backend: &str) {
    let path = dir.join(format!("{name}.tr"));
    fs::write(&path, src).unwrap();
    let out = Command::new(trout_bin())
        .env("TROUT_STD_PATH", std_path())
        .args(["run", "--backend", backend])
        .arg(&path)
        .output()
        .expect("run trout");
    assert!(
        out.status.success(),
        "{name} ({backend}) failed (code {:?}):\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn std_url_rfc3986_and_query_vectors() {
    let dir = temp_dir("url");
    for backend in ["cranelift", "llvm"] {
        run_trout_program(&dir, "url_suite", URL_SUITE, backend);
    }
}

#[test]
fn std_http_parser_smuggling_chunked_and_compression() {
    let dir = temp_dir("http_codec");
    for backend in ["cranelift", "llvm"] {
        run_trout_program(&dir, "http_codec", HTTP_CODEC_SUITE, backend);
    }
}

#[test]
fn std_http_sim_test_deterministic_loopback() {
    let dir = temp_dir("sim");
    let path = dir.join("sim_loopback.tr");
    fs::write(&path, SIM_LOOPBACK_SUITE).unwrap();
    let mut traces = Vec::new();
    for backend in ["cranelift", "llvm"] {
        let out = Command::new(trout_bin())
            .env("TROUT_STD_PATH", std_path())
            .args([
                "test",
                "--json",
                "--trace",
                "--backend",
                backend,
                "--seed",
                "42",
            ])
            .arg(&path)
            .output()
            .expect("run sim test");
        assert!(
            out.status.success(),
            "sim test ({backend}) failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let JsonVal::Object(report) =
            parse_json(std::str::from_utf8(&out.stdout).unwrap()).unwrap()
        else {
            panic!("invalid json report");
        };
        let JsonVal::Array(tests) = &report["tests"] else {
            panic!("missing tests array");
        };
        assert_eq!(tests.len(), 1);
        let JsonVal::Object(t) = &tests[0] else {
            panic!("invalid test object");
        };
        assert_eq!(t["deterministic"], JsonVal::Bool(true));
        let JsonVal::Array(events) = &t["trace"] else {
            panic!("missing trace");
        };
        let trace_text = events
            .iter()
            .map(JsonVal::to_pretty_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            trace_text.contains("net.recv")
                && trace_text.contains("net.NetSend")
                && trace_text.contains("net.NetResolve")
        );
        traces.push(trace_text);
    }
    assert_eq!(
        traces[0], traces[1],
        "Cranelift and LLVM sim traces diverged"
    );
}

#[test]
fn std_http_native_tcp_loopback() {
    let dir = temp_dir("native_tcp");
    for backend in ["cranelift", "llvm"] {
        run_trout_program(&dir, "native_tcp", NATIVE_TCP_LOOPBACK, backend);
    }
}

fn build_trout_exe(dir: &Path, name: &str, src: &str, backend: &str) -> PathBuf {
    let src_path = dir.join(format!("{name}_{backend}.tr"));
    let bin_path = dir.join(format!("{name}_{backend}"));
    fs::write(&src_path, src).unwrap();
    let out = Command::new(trout_bin())
        .env("TROUT_STD_PATH", std_path())
        .args(["build", "--bin", "--backend", backend, "-o"])
        .arg(&bin_path)
        .arg(&src_path)
        .output()
        .expect("build trout binary");
    assert!(
        out.status.success(),
        "build {name} ({backend}) failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    bin_path
}

#[test]
fn std_http_native_https_tls13_and_mtls_loopback() {
    let dir = temp_dir("native_tls");
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tls");
    let leaf = fixtures.join("server.der");
    let key = fixtures.join("server-key.der");
    let client_ca = fixtures.join("client-ca.der");
    let client_chain = fixtures.join("client-chain.pem");
    let client_key = fixtures.join("client-key.der");
    let root_der = dir.join("ca.der");
    fs::write(&root_der, CertificateDer::from_pem_slice(CA_PEM).unwrap()).unwrap();

    for (srv_backend, cli_backend, mode) in [
        ("cranelift", "llvm", "server-auth"),
        ("llvm", "cranelift", "mutual"),
    ] {
        let srv_exe = build_trout_exe(&dir, "https_srv", NATIVE_TLS_SERVER, srv_backend);
        let cli_exe = build_trout_exe(&dir, "https_cli", NATIVE_TLS_CLIENT, cli_backend);

        let mut cmd = Command::new(&srv_exe);
        cmd.arg(&leaf).arg(&key).arg(mode).stdout(Stdio::piped());
        if mode == "mutual" {
            cmd.arg(&client_ca);
        }
        let mut child = cmd.spawn().expect("spawn https server");
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let bound_addr = rx
            .recv_timeout(TLS_TIMEOUT)
            .expect("server bound addr timeout")
            .expect("server bound addr read");
        let port = bound_addr
            .rsplit_once(':')
            .expect("host:port")
            .1
            .to_string();

        let mut cli_cmd = Command::new(&cli_exe);
        cli_cmd.arg(&port).arg(&root_der).arg(mode);
        if mode == "mutual" {
            cli_cmd.arg(&client_chain).arg(&client_key);
        }
        let cli_out = cli_cmd.output().expect("run https client");
        let srv_status = child.wait().expect("wait https server");
        assert!(
            cli_out.status.success(),
            "https client ({mode}, {cli_backend}) failed (code {:?}):\nstdout:\n{}\nstderr:\n{}",
            cli_out.status.code(),
            String::from_utf8_lossy(&cli_out.stdout),
            String::from_utf8_lossy(&cli_out.stderr)
        );
        assert!(
            srv_status.success(),
            "https server ({mode}, {srv_backend}) failed: {srv_status:?}"
        );
    }
}
