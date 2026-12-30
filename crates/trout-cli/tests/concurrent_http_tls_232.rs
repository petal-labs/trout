//! Comprehensive integration, concurrency-barrier, mTLS/SPIFFE, overload, graceful shutdown,
//! restart/leak, invalid-config, and SimRuntime tests for concurrent HTTP/1.1 TCP & TLS (#232).

use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use trout_core::JsonVal;
use trout_lsp::json_rpc::parse_json;

const CA_PEM: &[u8] = include_bytes!("fixtures/tls/ca.pem");
const IO_TIMEOUT: Duration = Duration::from_secs(10);

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn tls_fixtures() -> PathBuf {
    repo_root().join("crates/trout-cli/tests/fixtures/tls")
}

fn trout_bin() -> &'static str {
    env!("CARGO_BIN_EXE_trout")
}

fn temp_dir(label: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "trout_http_232_{label}_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn parse_obj(text: &str) -> BTreeMap<String, JsonVal> {
    match parse_json(text).expect("valid JSON") {
        JsonVal::Object(map) => map,
        other => panic!("expected JSON object, got {other:?}"),
    }
}

fn as_int(map: &BTreeMap<String, JsonVal>, key: &str) -> i128 {
    match map.get(key) {
        Some(JsonVal::Int(n)) => *n,
        other => panic!("expected integer `{key}`, got {other:?}"),
    }
}

fn as_bool(map: &BTreeMap<String, JsonVal>, key: &str) -> bool {
    match map.get(key) {
        Some(JsonVal::Bool(b)) => *b,
        other => panic!("expected bool `{key}`, got {other:?}"),
    }
}

fn as_str<'a>(map: &'a BTreeMap<String, JsonVal>, key: &str) -> &'a str {
    match map.get(key) {
        Some(JsonVal::Str(s)) => s.as_str(),
        other => panic!("expected string `{key}`, got {other:?}"),
    }
}

fn build_trout_bin(dir: &Path, name: &str, src: &str, backend: &str) -> PathBuf {
    let file = dir.join(format!("{name}.tr"));
    fs::write(&file, src).unwrap();
    let exe = dir
        .join(format!("{name}_{backend}_bin"))
        .with_extension(std::env::consts::EXE_EXTENSION);
    let mut cmd = Command::new(trout_bin());
    cmd.env("TROUT_CACHE_DIR", dir.join("cache"));
    if backend == "llvm" {
        cmd.args(["build", "--bin", "--release", "-o"]);
    } else {
        cmd.args(["build", "--bin", "--backend", "cranelift", "-o"]);
    }
    let out = cmd.arg(&exe).arg(&file).output().unwrap();
    assert!(
        out.status.success(),
        "build ({backend}) failed for {name}:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    exe
}

fn parse_kv(line: &str) -> BTreeMap<String, i64> {
    let mut out = BTreeMap::new();
    for tok in line.split_whitespace() {
        if let Some((k, v)) = tok.split_once('=')
            && let Ok(n) = v.parse::<i64>()
        {
            out.insert(k.to_string(), n);
        }
    }
    out
}

fn read_http_response<R: Read>(stream: &mut R) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut header_end = None;
    let mut content_length: Option<usize> = None;
    loop {
        let n = match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::ConnectionReset
                ) =>
            {
                break;
            }
            Err(e) => panic!("read_http_response failed: {e}"),
        };
        buf.extend_from_slice(&chunk[..n]);
        if header_end.is_none()
            && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
        {
            let hend = pos + 4;
            header_end = Some(hend);
            let head_str = String::from_utf8_lossy(&buf[..pos]);
            for line in head_str.lines() {
                if let Some((k, v)) = line.split_once(':')
                    && k.trim().eq_ignore_ascii_case("content-length")
                {
                    content_length = v.trim().parse::<usize>().ok();
                }
            }
        }
        if let (Some(hend), Some(cl)) = (header_end, content_length)
            && buf.len() >= hend + cl
        {
            break;
        }
    }
    buf
}

fn make_tls_client_config(
    client_cert_der: Option<&Path>,
    client_key_der: Option<&Path>,
) -> Arc<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    for cert in CertificateDer::pem_slice_iter(CA_PEM) {
        roots.add(cert.unwrap()).unwrap();
    }
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots);
    let cfg = match (client_cert_der, client_key_der) {
        (Some(cert_p), Some(key_p)) => {
            let cert = CertificateDer::from(fs::read(cert_p).unwrap());
            let key = PrivateKeyDer::try_from(fs::read(key_p).unwrap()).unwrap();
            builder.with_client_auth_cert(vec![cert], key).unwrap()
        }
        _ => builder.with_no_client_auth(),
    };
    Arc::new(cfg)
}

fn assert_clean_telemetry(tel: &BTreeMap<String, JsonVal>, max_peak_tasks: Option<i128>) {
    assert_eq!(as_str(tel, "time_domain"), "native", "{tel:?}");
    assert!(
        as_bool(tel, "reconciled"),
        "telemetry not reconciled: {tel:?}"
    );
    assert_eq!(as_int(tel, "live_tasks"), 0, "leaked live_tasks: {tel:?}");
    assert_eq!(as_int(tel, "handles_live"), 0, "leaked handles: {tel:?}");
    assert_eq!(
        as_int(tel, "threads_spawned"),
        0,
        "unexpected OS threads: {tel:?}"
    );
    assert_eq!(
        as_int(tel, "premature_reclaim_rejections"),
        0,
        "premature reclaim rejected: {tel:?}"
    );
    if let Some(cap) = max_peak_tasks {
        assert!(
            as_int(tel, "peak_tasks") <= cap,
            "peak_tasks exceeded bound {cap}: {tel:?}"
        );
    }
}

const TCP_CONCURRENT_SERVER_SRC: &str = r#"use std::bytes
use std::channel
use std::env
use std::fmt
use std::http
use std::net

struct AppHandler {
    tag: i64,
}

impl http::Handler for AppHandler {
    pub fn handle(mut self, mut p: @stack, request_msg: http::Request) -> Result[http::Response, http::HttpError] @p ! Alloc(p) {
        if request_msg.target.eq("/large") {
            let mut body = match Bytes::try_alloc(mut p, 8192, 65) {
                Ok(b) => b,
                Err(_) => return Err(http::HttpPoolFull),
            }
            return http::response_bytes(mut p, http::status_ok(), "application/octet-stream", body)
        }
        if request_msg.target.eq("/slow") {
            return http::response_text(mut p, http::status_ok(), "slow-done")
        }
        http::response_text(mut p, http::status_ok(), "fast-ok")
    }
}

fn ctrl_watcher(move ctl: net::TcpListener, stop_in: channel::Channel[bool]) -> Result[bool, i64] ! Async, Net {
    let mut stop = stop_in
    let mut l = ctl
    pool p = StackPool::fixed(512)
    match l.accept(mut p, 30000).await {
        Ok(st) => {
            let _ = net::close_stream(move st)
        },
        Err(_) => {
        },
    }
    let _ = l.close()
    let _ = stop.try_send(true)
    Ok(true)
}

fn run_tcp_srv(move listener: net::TcpListener, stop: channel::Channel[bool], max_conns: i64, read_ms: i64, grace_ms: i64, reject_mode: i64) -> Result[http::ConcurrentStats, i64] ! Async, Net, Clock, Mem {
    let mut cfg = http::default_server_config()
    cfg.read_timeout_ms = read_ms
    cfg.write_timeout_ms = read_ms
    cfg.keep_alive_timeout_ms = read_ms
    cfg.accept_poll_ms = 10
    cfg.max_requests_per_conn = 8
    let mut opts = http::default_concurrent_config()
    opts.max_connections = max_conns
    opts.shutdown_grace_ms = grace_ms
    opts.max_reject_burst = 4
    opts.overload = if reject_mode == 1 {
        http::Reject503
    } else {
        http::Backpressure
    }
    let srv = http::server(cfg)
    match srv.serve_tcp_concurrent_stats[AppHandler](move listener, stop, opts, AppHandler { tag: 1 }).await {
        Ok(st) => Ok(st),
        Err(_) => Err(1),
    }
}

fn listener_addr_str(mut p: @stack, l: net::TcpListener) -> Result[Str, i64] @p ! Alloc(p), Net {
    let mut abuf = match Bytes::try_alloc(mut p, 64, 0) {
        Ok(b) => b,
        Err(_) => return Err(1),
    }
    let n = match l.local_addr(mut abuf) {
        Ok(v) => v,
        Err(_) => return Err(2),
    }
    let view = match bytes::slice(abuf, 0, n) {
        Some(v) => v,
        None => return Err(3),
    }
    match Str::from_bytes(mut p, view) {
        Ok(s) => Ok(s),
        Err(_) => Err(4),
    }
}

pub fn main() -> i64 ! Async, Clock, Env, IO, Net, Mem {
    pool p = StackPool::fixed(16384)
    let mut max_conns: i64 = 2
    let mut read_ms: i64 = 3000
    let mut grace_ms: i64 = 2000
    let mut reject_mode: i64 = 0
    let mut cycles: i64 = 1
    match env::args(mut p, 1024) {
        Ok(args) => {
            if args.len > 1 {
                match fmt::parse_i64(args[1]) { Some(v) => { max_conns = v }, None => {} }
            }
            if args.len > 2 {
                match fmt::parse_i64(args[2]) { Some(v) => { read_ms = v }, None => {} }
            }
            if args.len > 3 {
                match fmt::parse_i64(args[3]) { Some(v) => { grace_ms = v }, None => {} }
            }
            if args.len > 4 {
                match fmt::parse_i64(args[4]) { Some(v) => { reject_mode = v }, None => {} }
            }
            if args.len > 5 {
                match fmt::parse_i64(args[5]) { Some(v) => { cycles = v }, None => {} }
            }
        },
        Err(_) => {},
    }
    for cycle in 0..cycles {
        pool cp = StackPool::fixed(4096)
        let data_l = match net::listen(mut cp, "127.0.0.1:0") {
            Ok(l) => l,
            Err(_) => return 10,
        }
        let ctl_l = match net::listen(mut cp, "127.0.0.1:0") {
            Ok(l) => l,
            Err(_) => {
                let _ = data_l.close()
                return 11
            },
        }
        let data_addr = match listener_addr_str(mut cp, data_l) {
            Ok(s) => s,
            Err(_) => {
                let _ = data_l.close()
                let _ = ctl_l.close()
                return 12
            },
        }
        let ctl_addr = match listener_addr_str(mut cp, ctl_l) {
            Ok(s) => s,
            Err(_) => {
                let _ = data_l.close()
                let _ = ctl_l.close()
                return 13
            },
        }
        let stop = match channel::bounded[bool](mut cp, 1) {
            Ok(c) => c,
            Err(_) => {
                let _ = data_l.close()
                let _ = ctl_l.close()
                return 14
            },
        }
        let stop_ctl = stop
        let mut w = match fmt::writer(mut cp, 256) {
            Ok(x) => x,
            Err(_) => {
                let _ = data_l.close()
                let _ = ctl_l.close()
                return 15
            },
        }
        let _ = w.write_str("READY ")
        let _ = w.write_str(data_addr)
        let _ = w.write_str(" ")
        let _ = w.write_str(ctl_addr)
        println(fmt::finish_view(w))
        let mut outer_tasks = TaskPool::fixed(2)
        let joined = async scope(mut outer_tasks) |s| {
            let t_srv = s.spawn(run_tcp_srv(move data_l, stop, max_conns, read_ms, grace_ms, reject_mode))
            let t_ctl = s.spawn(ctrl_watcher(move ctl_l, stop_ctl))
            s.try_join(t_srv, t_ctl).await
        }
        match joined {
            Ok((st, _)) => {
                let mut sw = match fmt::writer(mut cp, 256) {
                    Ok(x) => x,
                    Err(_) => return 16,
                }
                let _ = sw.write_str("STATS cycle=")
                let _ = sw.write_i64(cycle)
                let _ = sw.write_str(" served=")
                let _ = sw.write_i64(st.served_requests)
                let _ = sw.write_str(" accepted=")
                let _ = sw.write_i64(st.accepted_conns)
                let _ = sw.write_str(" rejected=")
                let _ = sw.write_i64(st.rejected_conns)
                let _ = sw.write_str(" failed=")
                let _ = sw.write_i64(st.failed_conns)
                let _ = sw.write_str(" timed_out=")
                let _ = sw.write_i64(st.timed_out_conns)
                let _ = sw.write_str(" handshake_failures=")
                let _ = sw.write_i64(st.handshake_failures)
                let _ = sw.write_str(" cancelled=")
                let _ = sw.write_i64(st.cancelled_on_shutdown)
                println(fmt::finish_view(sw))
            },
            Err(_) => return 20,
        }
    }
    0
}
"#;

const TLS_CONCURRENT_SERVER_SRC: &str = r#"use std::bytes
use std::channel
use std::env
use std::fmt
use std::http
use std::net
use std::tls

struct TlsAppHandler {
    tag: i64,
}

impl http::Handler for TlsAppHandler {
    pub fn handle(mut self, mut p: @stack, request_msg: http::Request) -> Result[http::Response, http::HttpError] @p ! Alloc(p) {
        if request_msg.target.eq("/fast2") {
            return http::response_text(mut p, http::status_ok(), "tls-fast-2")
        }
        if request_msg.target.eq("/spiffe") {
            return http::response_text(mut p, http::status_ok(), "spiffe-authorized")
        }
        http::response_text(mut p, http::status_ok(), "tls-fast-ok")
    }
}

fn ctrl_watcher(move ctl: net::TcpListener, stop_in: channel::Channel[bool]) -> Result[bool, i64] ! Async, Net {
    let mut stop = stop_in
    let mut l = ctl
    pool p = StackPool::fixed(512)
    match l.accept(mut p, 30000).await {
        Ok(st) => {
            let _ = net::close_stream(move st)
        },
        Err(_) => {
        },
    }
    let _ = l.close()
    let _ = stop.try_send(true)
    Ok(true)
}

fn run_tls_srv(move listener: tls::TlsListener, stop: channel::Channel[bool], max_conns: i64, hs_ms: i64, read_ms: i64, grace_ms: i64, reject_mode: i64) -> Result[http::ConcurrentStats, i64] ! Async, Net, Rand, Clock, Mem {
    let mut cfg = http::default_server_config()
    cfg.read_timeout_ms = read_ms
    cfg.write_timeout_ms = read_ms
    cfg.keep_alive_timeout_ms = read_ms
    cfg.accept_poll_ms = 10
    cfg.max_requests_per_conn = 8
    let mut opts = http::default_concurrent_config()
    opts.max_connections = max_conns
    opts.handshake_timeout_ms = hs_ms
    opts.shutdown_grace_ms = grace_ms
    opts.max_reject_burst = 4
    opts.overload = if reject_mode == 1 {
        http::Reject503
    } else {
        http::Backpressure
    }
    let srv = http::server(cfg)
    match srv.serve_tls_concurrent_stats[TlsAppHandler](move listener, stop, opts, TlsAppHandler { tag: 1 }).await {
        Ok(st) => Ok(st),
        Err(_) => Err(1),
    }
}

fn tcp_addr_str(mut p: @stack, l: net::TcpListener) -> Result[Str, i64] @p ! Alloc(p), Net {
    let mut abuf = match Bytes::try_alloc(mut p, 64, 0) {
        Ok(b) => b,
        Err(_) => return Err(1),
    }
    let n = match l.local_addr(mut abuf) {
        Ok(v) => v,
        Err(_) => return Err(2),
    }
    let view = match bytes::slice(abuf, 0, n) {
        Some(v) => v,
        None => return Err(3),
    }
    match Str::from_bytes(mut p, view) {
        Ok(s) => Ok(s),
        Err(_) => Err(4),
    }
}

fn tls_addr_str(mut p: @stack, l: tls::TlsListener) -> Result[Str, i64] @p ! Alloc(p), Net {
    let mut abuf = match Bytes::try_alloc(mut p, 64, 0) {
        Ok(b) => b,
        Err(_) => return Err(1),
    }
    let n = match tls::listener_addr(l, mut abuf) {
        Ok(v) => v,
        Err(_) => return Err(2),
    }
    let view = match bytes::slice(abuf, 0, n) {
        Some(v) => v,
        None => return Err(3),
    }
    match Str::from_bytes(mut p, view) {
        Ok(s) => Ok(s),
        Err(_) => Err(4),
    }
}

pub fn main() -> i64 ! Async, Clock, Env, FS, IO, Net, Rand, Mem {
    pool p = StackPool::fixed(65536)
    let args = match env::args(mut p, 4096) {
        Ok(a) => a,
        Err(_) => return 1,
    }
    // args: cert key max_conns hs_ms read_ms grace_ms reject_mode [client_ca spiffe_uri]
    if args.len < 8 {
        return 2
    }
    let cert_path = args[1]
    let key_path = args[2]
    let max_conns = match fmt::parse_i64(args[3]) { Some(v) => v, None => 2 }
    let hs_ms = match fmt::parse_i64(args[4]) { Some(v) => v, None => 2500 }
    let read_ms = match fmt::parse_i64(args[5]) { Some(v) => v, None => 3000 }
    let grace_ms = match fmt::parse_i64(args[6]) { Some(v) => v, None => 2000 }
    let reject_mode = match fmt::parse_i64(args[7]) { Some(v) => v, None => 0 }

    let tls_l = if args.len >= 10 {
        match tls::listen_mutual_authorized_from_files(
            mut p,
            "127.0.0.1:0",
            cert_path,
            key_path,
            args[8],
            tls::RequireSpiffeUri(args[9]),
            tls::PreferHybrid,
        ) {
            Ok(l) => l,
            Err(_) => return 3,
        }
    } else {
        match tls::listen_from_files(mut p, "127.0.0.1:0", cert_path, key_path, tls::PreferHybrid) {
            Ok(l) => l,
            Err(_) => return 4,
        }
    }
    let ctl_l = match net::listen(mut p, "127.0.0.1:0") {
        Ok(l) => l,
        Err(_) => {
            let _ = tls::close_listener(move tls_l)
            return 5
        },
    }
    let data_addr = match tls_addr_str(mut p, tls_l) {
        Ok(s) => s,
        Err(_) => {
            let _ = tls::close_listener(move tls_l)
            let _ = ctl_l.close()
            return 6
        },
    }
    let ctl_addr = match tcp_addr_str(mut p, ctl_l) {
        Ok(s) => s,
        Err(_) => {
            let _ = tls::close_listener(move tls_l)
            let _ = ctl_l.close()
            return 7
        },
    }
    let stop = match channel::bounded[bool](mut p, 1) {
        Ok(c) => c,
        Err(_) => {
            let _ = tls::close_listener(move tls_l)
            let _ = ctl_l.close()
            return 8
        },
    }
    let stop_ctl = stop
    let mut w = match fmt::writer(mut p, 256) {
        Ok(x) => x,
        Err(_) => {
            let _ = tls::close_listener(move tls_l)
            let _ = ctl_l.close()
            return 9
        },
    }
    let _ = w.write_str("READY ")
    let _ = w.write_str(data_addr)
    let _ = w.write_str(" ")
    let _ = w.write_str(ctl_addr)
    println(fmt::finish_view(w))

    let mut outer_tasks = TaskPool::fixed(2)
    let joined = async scope(mut outer_tasks) |s| {
        let t_srv = s.spawn(run_tls_srv(move tls_l, stop, max_conns, hs_ms, read_ms, grace_ms, reject_mode))
        let t_ctl = s.spawn(ctrl_watcher(move ctl_l, stop_ctl))
        s.try_join(t_srv, t_ctl).await
    }
    match joined {
        Ok((st, _)) => {
            let mut sw = match fmt::writer(mut p, 256) {
                Ok(x) => x,
                Err(_) => return 10,
            }
            let _ = sw.write_str("STATS served=")
            let _ = sw.write_i64(st.served_requests)
            let _ = sw.write_str(" accepted=")
            let _ = sw.write_i64(st.accepted_conns)
            let _ = sw.write_str(" rejected=")
            let _ = sw.write_i64(st.rejected_conns)
            let _ = sw.write_str(" failed=")
            let _ = sw.write_i64(st.failed_conns)
            let _ = sw.write_str(" timed_out=")
            let _ = sw.write_i64(st.timed_out_conns)
            let _ = sw.write_str(" handshake_failures=")
            let _ = sw.write_i64(st.handshake_failures)
            let _ = sw.write_str(" cancelled=")
            let _ = sw.write_i64(st.cancelled_on_shutdown)
            println(fmt::finish_view(sw))
            0
        },
        Err(_) => 11,
    }
}
"#;

#[test]
fn tcp_concurrent_slow_header_barrier_malformed_keepalive_and_large_body_both_backends() {
    let dir = temp_dir("tcp_barrier");
    for backend in ["cranelift", "llvm"] {
        let exe = build_trout_bin(&dir, "tcp_srv", TCP_CONCURRENT_SERVER_SRC, backend);
        let tel_path = dir.join(format!("tcp_{backend}_tel.json"));

        let mut child = Command::new(&exe)
            .args(["2", "3000", "2000", "0", "1"])
            .env("TROUT_TELEMETRY_OUT", &tel_path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let mut ready = String::new();
        reader.read_line(&mut ready).unwrap();
        let parts: Vec<&str> = ready.split_whitespace().collect();
        assert_eq!(parts.first().copied(), Some("READY"), "ready={ready:?}");
        let data_addr = parts[1].to_string();
        let ctrl_addr = parts[2].to_string();

        // Barrier proof: Client 1 opens TCP and sends incomplete HTTP headers, then blocks until
        // Client 2 completes TWO keep-alive requests (including an 8 KiB body) on a second slot.
        let (slow_sent_tx, slow_sent_rx) = mpsc::channel::<()>();
        let (release_slow_tx, release_slow_rx) = mpsc::channel::<()>();
        let slow_addr = data_addr.clone();
        let slow_handle = thread::spawn(move || {
            let mut s = TcpStream::connect(&slow_addr).unwrap();
            s.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
            s.write_all(b"GET /slow ").unwrap();
            s.flush().unwrap();
            slow_sent_tx.send(()).unwrap();
            release_slow_rx.recv().unwrap();
            s.write_all(b"HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .unwrap();
            s.flush().unwrap();
            let resp = read_http_response(&mut s);
            let resp_s = String::from_utf8_lossy(&resp).into_owned();
            assert!(
                resp_s.starts_with("HTTP/1.1 200 OK"),
                "slow resp={resp_s:?}"
            );
            assert!(resp_s.ends_with("slow-done"), "slow body={resp_s:?}");
        });

        slow_sent_rx.recv().unwrap();
        // Give the server reactor a moment to accept Client 1 and park on partial headers.
        thread::sleep(Duration::from_millis(30));

        // Client 2 MUST complete while Client 1 is still blocked on `release_slow_rx`!
        let t0 = Instant::now();
        {
            let mut s2 = TcpStream::connect(&data_addr).unwrap();
            s2.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
            s2.write_all(b"GET /fast HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();
            s2.flush().unwrap();
            let r1 = read_http_response(&mut s2);
            let r1_s = String::from_utf8_lossy(&r1);
            assert!(r1_s.starts_with("HTTP/1.1 200 OK"), "r1={r1_s:?}");
            assert!(r1_s.ends_with("fast-ok"), "r1={r1_s:?}");

            // Second keep-alive request with 8 KiB response body.
            s2.write_all(b"GET /large HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .unwrap();
            s2.flush().unwrap();
            let r2 = read_http_response(&mut s2);
            let head_end = r2.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
            let head = String::from_utf8_lossy(&r2[..head_end]);
            assert!(head.starts_with("HTTP/1.1 200 OK"), "r2 head={head:?}");
            assert_eq!(r2.len() - head_end, 8192);
            assert!(r2[head_end..].iter().all(|&b| b == b'A'));
        }
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "fast client blocked behind slow peer ({backend}): {:?}",
            t0.elapsed()
        );

        // Release Client 1 only AFTER Client 2 succeeded!
        release_slow_tx.send(()).unwrap();
        slow_handle.join().unwrap();

        // Malformed HTTP isolation + abrupt disconnect + healthy peer.
        {
            let mut bad = TcpStream::connect(&data_addr).unwrap();
            bad.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
            bad.write_all(b"BAD\r\n\r\n").unwrap();
            bad.flush().unwrap();
            let resp = read_http_response(&mut bad);
            let resp_s = String::from_utf8_lossy(&resp);
            assert!(
                resp_s.starts_with("HTTP/1.1 400 "),
                "expected 400 for malformed HTTP, got {resp_s:?}"
            );
        }
        {
            // Abrupt disconnect with 0 bytes.
            let abrupt = TcpStream::connect(&data_addr).unwrap();
            drop(abrupt);
        }
        {
            let mut healthy = TcpStream::connect(&data_addr).unwrap();
            healthy.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
            healthy
                .write_all(b"GET /ok HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .unwrap();
            healthy.flush().unwrap();
            let resp = read_http_response(&mut healthy);
            assert!(String::from_utf8_lossy(&resp).ends_with("fast-ok"));
        }

        // Trigger deterministic graceful shutdown.
        let _ = TcpStream::connect(&ctrl_addr).unwrap();

        let mut stats_line = String::new();
        reader.read_line(&mut stats_line).unwrap();
        let status = child.wait().unwrap();
        assert!(status.success(), "server ({backend}) failed: {status:?}");
        let kv = parse_kv(&stats_line);
        assert_eq!(kv.get("served").copied(), Some(4), "stats={stats_line:?}");
        assert!(
            kv.get("failed").copied().unwrap_or(0) >= 1,
            "expected malformed peer counted in failed_conns: {stats_line:?}"
        );
        assert_eq!(
            kv.get("cancelled").copied(),
            Some(0),
            "stats={stats_line:?}"
        );

        let tel = parse_obj(&fs::read_to_string(&tel_path).unwrap());
        // Outer scope has 2 tasks + inner group has cap 2 => peak_tasks bounded by 4.
        assert_clean_telemetry(&tel, Some(4));
    }
}

#[test]
fn tls_concurrent_stalled_handshake_barrier_and_keepalive_both_backends() {
    let dir = temp_dir("tls_barrier");
    let fixtures = tls_fixtures();
    let cert_path = fixtures.join("server.der");
    let key_path = fixtures.join("server-key.der");
    let tls_cfg = make_tls_client_config(None, None);

    for backend in ["cranelift", "llvm"] {
        let exe = build_trout_bin(&dir, "tls_srv", TLS_CONCURRENT_SERVER_SRC, backend);
        let tel_path = dir.join(format!("tls_{backend}_tel.json"));

        let mut child = Command::new(&exe)
            .args([
                cert_path.to_str().unwrap(),
                key_path.to_str().unwrap(),
                "2",    // max_connections
                "2500", // handshake_timeout_ms
                "3000", // read_timeout_ms
                "2000", // shutdown_grace_ms
                "0",    // Backpressure
            ])
            .env("TROUT_TELEMETRY_OUT", &tel_path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let mut ready = String::new();
        reader.read_line(&mut ready).unwrap();
        let parts: Vec<&str> = ready.split_whitespace().collect();
        assert_eq!(parts.first().copied(), Some("READY"), "ready={ready:?}");
        let data_addr = parts[1].to_string();
        let ctrl_addr = parts[2].to_string();

        // Proof 1: Raw TCP peer stalls with 0 bytes (incomplete TLS handshake); fast TLS 1.3
        // keep-alive client MUST complete both requests BEFORE the stalled peer is released!
        let (stalled_conn_tx, stalled_conn_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let stall_addr = data_addr.clone();
        let stall_handle = thread::spawn(move || {
            let s = TcpStream::connect(&stall_addr).unwrap();
            stalled_conn_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            drop(s);
        });
        stalled_conn_rx.recv().unwrap();
        thread::sleep(Duration::from_millis(30));

        let t0 = Instant::now();
        {
            let mut tcp = TcpStream::connect(&data_addr).unwrap();
            tcp.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
            let sni = ServerName::try_from("localhost").unwrap();
            let mut conn = rustls::ClientConnection::new(tls_cfg.clone(), sni).unwrap();
            let mut tls = rustls::Stream::new(&mut conn, &mut tcp);
            tls.write_all(b"GET /fast HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();
            tls.flush().unwrap();
            let r1 = read_http_response(&mut tls);
            assert!(
                String::from_utf8_lossy(&r1).ends_with("tls-fast-ok"),
                "r1={:?}",
                String::from_utf8_lossy(&r1)
            );
            tls.write_all(b"GET /fast2 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .unwrap();
            tls.flush().unwrap();
            let r2 = read_http_response(&mut tls);
            assert!(
                String::from_utf8_lossy(&r2).ends_with("tls-fast-2"),
                "r2={:?}",
                String::from_utf8_lossy(&r2)
            );
        }
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "fast TLS client blocked behind 0-byte stalled handshake ({backend}): {:?}",
            t0.elapsed()
        );
        release_tx.send(()).unwrap();
        stall_handle.join().unwrap();

        // Proof 2: Peer writes 5 partial TLS ClientHello header bytes and stalls; second fast
        // TLS 1.3 peer MUST complete BEFORE the partial-ClientHello peer is released!
        let (p_tx, p_rx) = mpsc::channel::<()>();
        let (p_rel_tx, p_rel_rx) = mpsc::channel::<()>();
        let p_addr = data_addr.clone();
        let partial_handle = thread::spawn(move || {
            let mut s = TcpStream::connect(&p_addr).unwrap();
            s.write_all(&[0x16, 0x03, 0x01, 0x00, 0x80]).unwrap();
            s.flush().unwrap();
            p_tx.send(()).unwrap();
            p_rel_rx.recv().unwrap();
            drop(s);
        });
        p_rx.recv().unwrap();
        thread::sleep(Duration::from_millis(30));

        let t1 = Instant::now();
        {
            let mut tcp = TcpStream::connect(&data_addr).unwrap();
            tcp.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
            let sni = ServerName::try_from("localhost").unwrap();
            let mut conn = rustls::ClientConnection::new(tls_cfg.clone(), sni).unwrap();
            let mut tls = rustls::Stream::new(&mut conn, &mut tcp);
            tls.write_all(b"GET /fast HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .unwrap();
            tls.flush().unwrap();
            let r3 = read_http_response(&mut tls);
            assert!(
                String::from_utf8_lossy(&r3).ends_with("tls-fast-ok"),
                "r3={:?}",
                String::from_utf8_lossy(&r3)
            );
        }
        assert!(
            t1.elapsed() < Duration::from_secs(2),
            "fast TLS client blocked behind partial-ClientHello peer ({backend}): {:?}",
            t1.elapsed()
        );
        p_rel_tx.send(()).unwrap();
        partial_handle.join().unwrap();

        // Give failed handshakes a brief moment to tally, then shut down cleanly.
        thread::sleep(Duration::from_millis(40));
        let _ = TcpStream::connect(&ctrl_addr).unwrap();

        let mut stats_line = String::new();
        reader.read_line(&mut stats_line).unwrap();
        let status = child.wait().unwrap();
        assert!(
            status.success(),
            "TLS server ({backend}) failed: {status:?}"
        );
        let kv = parse_kv(&stats_line);
        assert_eq!(kv.get("served").copied(), Some(3), "stats={stats_line:?}");
        assert!(
            kv.get("handshake_failures").copied().unwrap_or(0) >= 2,
            "expected >=2 handshake failures: {stats_line:?}"
        );

        let tel = parse_obj(&fs::read_to_string(&tel_path).unwrap());
        assert_clean_telemetry(&tel, Some(4));
    }
}

#[test]
fn tls_concurrent_mtls_spiffe_authorization_rejects_unauthorized_without_handler() {
    let dir = temp_dir("tls_spiffe");
    let fixtures = tls_fixtures();
    let cert_path = fixtures.join("server.der");
    let key_path = fixtures.join("server-key.der");
    let client_ca = fixtures.join("spiffe-ca.der");
    let match_cert = fixtures.join("spiffe-match.der");
    let diff_cert = fixtures.join("spiffe-different.der");
    let client_key = fixtures.join("client-key.der");

    let exe = build_trout_bin(
        &dir,
        "tls_spiffe_srv",
        TLS_CONCURRENT_SERVER_SRC,
        "cranelift",
    );
    let tel_path = dir.join("tls_spiffe_tel.json");

    let mut child = Command::new(&exe)
        .args([
            cert_path.to_str().unwrap(),
            key_path.to_str().unwrap(),
            "4",
            "2500",
            "3000",
            "2000",
            "0",
            client_ca.to_str().unwrap(),
            "spiffe://trout.test/workers/one",
        ])
        .env("TROUT_TELEMETRY_OUT", &tel_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut ready = String::new();
    reader.read_line(&mut ready).unwrap();
    let parts: Vec<&str> = ready.split_whitespace().collect();
    assert_eq!(parts.first().copied(), Some("READY"), "ready={ready:?}");
    let data_addr = parts[1].to_string();
    let ctrl_addr = parts[2].to_string();

    let bad_cfg = make_tls_client_config(Some(&diff_cert), Some(&client_key));
    let good_cfg = make_tls_client_config(Some(&match_cert), Some(&client_key));

    // Fire unauthorized and authorized clients concurrently.
    let bad_addr = data_addr.clone();
    let bad_handle = thread::spawn(move || {
        let mut tcp = TcpStream::connect(&bad_addr).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let sni = ServerName::try_from("localhost").unwrap();
        let mut conn = rustls::ClientConnection::new(bad_cfg, sni).unwrap();
        let mut tls = rustls::Stream::new(&mut conn, &mut tcp);
        let write_res =
            tls.write_all(b"GET /spiffe HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        let mut buf = Vec::new();
        let read_res = tls.read_to_end(&mut buf);
        // Unauthorized SPIFFE client must NOT receive a 200 OK handler response.
        let body = String::from_utf8_lossy(&buf);
        assert!(
            write_res.is_err() || read_res.is_err() || !body.contains("spiffe-authorized"),
            "unauthorized SPIFFE peer unexpectedly reached handler: {body:?}"
        );
    });

    let good_addr = data_addr.clone();
    let good_handle = thread::spawn(move || {
        let mut tcp = TcpStream::connect(&good_addr).unwrap();
        tcp.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        let sni = ServerName::try_from("localhost").unwrap();
        let mut conn = rustls::ClientConnection::new(good_cfg, sni).unwrap();
        let mut tls = rustls::Stream::new(&mut conn, &mut tcp);
        tls.write_all(b"GET /spiffe HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        tls.flush().unwrap();
        let resp = read_http_response(&mut tls);
        let resp_s = String::from_utf8_lossy(&resp);
        assert!(
            resp_s.starts_with("HTTP/1.1 200 OK") && resp_s.ends_with("spiffe-authorized"),
            "authorized SPIFFE peer failed: {resp_s:?}"
        );
    });

    bad_handle.join().unwrap();
    good_handle.join().unwrap();
    thread::sleep(Duration::from_millis(40));
    let _ = TcpStream::connect(&ctrl_addr).unwrap();

    let mut stats_line = String::new();
    reader.read_line(&mut stats_line).unwrap();
    let status = child.wait().unwrap();
    assert!(status.success(), "SPIFFE server failed: {status:?}");
    let kv = parse_kv(&stats_line);
    assert_eq!(
        kv.get("served").copied(),
        Some(1),
        "only authorized client may reach handler: {stats_line:?}"
    );
    assert!(
        kv.get("handshake_failures").copied().unwrap_or(0) >= 1,
        "unauthorized SPIFFE client must record handshake failure: {stats_line:?}"
    );

    let tel = parse_obj(&fs::read_to_string(&tel_path).unwrap());
    assert_clean_telemetry(&tel, Some(6));
}

#[test]
fn overload_reject503_graceful_drain_cancel_after_grace_and_restart_cycles() {
    let dir = temp_dir("overload_restart");
    let exe = build_trout_bin(&dir, "tcp_overload", TCP_CONCURRENT_SERVER_SRC, "cranelift");
    let tel_path = dir.join("tcp_overload_tel.json");

    // 3 consecutive overload + graceful-shutdown + cancel-after-grace + restart cycles in one process!
    // max_connections=2, read_timeout_ms=5000, shutdown_grace_ms=1000, Reject503=1, cycles=3
    let mut child = Command::new(&exe)
        .args(["2", "5000", "1000", "1", "3"])
        .env("TROUT_TELEMETRY_OUT", &tel_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());

    for cycle in 0..3 {
        let mut ready = String::new();
        reader.read_line(&mut ready).unwrap();
        let parts: Vec<&str> = ready.split_whitespace().collect();
        assert_eq!(
            parts.first().copied(),
            Some("READY"),
            "cycle {cycle} ready={ready:?}"
        );
        let data_addr = parts[1].to_string();
        let ctrl_addr = parts[2].to_string();

        // Saturate both slots:
        // Slot 1: permanently stalled on partial headers (will be cancelled after grace_ms=1000ms,
        // well before read_timeout_ms=5000ms).
        let mut stalled = TcpStream::connect(&data_addr).unwrap();
        stalled
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stalled.write_all(b"GET /stalled ").unwrap();
        stalled.flush().unwrap();

        // Slot 2: starts partial headers, finishes inside shutdown_grace_ms once shutdown starts!
        let mut draining = TcpStream::connect(&data_addr).unwrap();
        draining
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        draining.write_all(b"GET /slow ").unwrap();
        draining.flush().unwrap();

        // Wait until both slots are admitted and server enters full-capacity path.
        thread::sleep(Duration::from_millis(80));

        // Excess peer #3 under Reject503 MUST receive HTTP 503 Service Unavailable!
        let mut excess = TcpStream::connect(&data_addr).unwrap();
        excess
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let _ = excess.write_all(b"GET /over HTTP/1.1\r\nHost: localhost\r\n\r\n");
        let resp_503 = read_http_response(&mut excess);
        let resp_503_s = String::from_utf8_lossy(&resp_503);
        assert!(
            resp_503_s.starts_with("HTTP/1.1 503 Service Unavailable"),
            "cycle {cycle}: expected 503 under Reject503, got {resp_503_s:?}"
        );

        // Initiate graceful shutdown while BOTH stalled + draining are active.
        let _ = TcpStream::connect(&ctrl_addr).unwrap();
        thread::sleep(Duration::from_millis(25));

        // Complete draining peer well inside the 1000ms shutdown_grace_ms window.
        draining
            .write_all(b"HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        draining.flush().unwrap();
        let drain_resp = read_http_response(&mut draining);
        let drain_s = String::from_utf8_lossy(&drain_resp);
        assert!(
            drain_s.starts_with("HTTP/1.1 200 OK") && drain_s.ends_with("slow-done"),
            "cycle {cycle}: in-flight peer should finish during grace period, got {drain_s:?}"
        );

        // Stalled peer stays open until server cancels it after 1000ms grace window.
        let mut stats_line = String::new();
        reader.read_line(&mut stats_line).unwrap();
        drop(stalled);

        let kv = parse_kv(&stats_line);
        assert_eq!(
            kv.get("cycle").copied(),
            Some(cycle),
            "stats={stats_line:?}"
        );
        assert_eq!(kv.get("served").copied(), Some(1), "stats={stats_line:?}");
        assert!(
            kv.get("rejected").copied().unwrap_or(0) >= 1,
            "cycle {cycle}: expected rejected_conns >= 1: {stats_line:?}"
        );
        assert!(
            kv.get("cancelled").copied().unwrap_or(0) >= 1,
            "cycle {cycle}: expected cancelled_on_shutdown >= 1: {stats_line:?}"
        );
    }

    let status = child.wait().unwrap();
    assert!(
        status.success(),
        "restart cycles process failed: {status:?}"
    );
    let tel = parse_obj(&fs::read_to_string(&tel_path).unwrap());
    assert_clean_telemetry(&tel, Some(4));

    // Also verify TLS Reject503 closes excess peer without handshake while active peer completes.
    let fixtures = tls_fixtures();
    let tls_exe = build_trout_bin(&dir, "tls_reject", TLS_CONCURRENT_SERVER_SRC, "cranelift");
    let tls_tel_path = dir.join("tls_reject_tel.json");
    let mut tls_child = Command::new(&tls_exe)
        .args([
            fixtures.join("server.der").to_str().unwrap(),
            fixtures.join("server-key.der").to_str().unwrap(),
            "1",    // max_connections = 1
            "3000", // hs_ms
            "3000", // read_ms
            "400",  // grace_ms
            "1",    // Reject503 (immediate close on TLS without handshake)
        ])
        .env("TROUT_TELEMETRY_OUT", &tls_tel_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut tls_reader = BufReader::new(tls_child.stdout.take().unwrap());
    let mut tls_ready = String::new();
    tls_reader.read_line(&mut tls_ready).unwrap();
    let tp: Vec<&str> = tls_ready.split_whitespace().collect();
    assert_eq!(
        tp.first().copied(),
        Some("READY"),
        "tls_ready={tls_ready:?}"
    );
    let tls_data = tp[1].to_string();
    let tls_ctrl = tp[2].to_string();

    // Occupy the single TLS slot with a stalled TCP connection.
    let tls_stalled = TcpStream::connect(&tls_data).unwrap();
    thread::sleep(Duration::from_millis(80));

    // Excess peer should be closed immediately without handshaking.
    let mut tls_excess = TcpStream::connect(&tls_data).unwrap();
    tls_excess
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut excess_buf = [0u8; 64];
    let read_res = tls_excess.read(&mut excess_buf);
    assert!(
        matches!(read_res, Ok(0)) || read_res.is_err(),
        "expected immediate close for overloaded TLS peer, got {read_res:?}"
    );

    let _ = TcpStream::connect(&tls_ctrl).unwrap();
    let mut tls_stats = String::new();
    tls_reader.read_line(&mut tls_stats).unwrap();
    drop(tls_stalled);
    let tls_status = tls_child.wait().unwrap();
    assert!(tls_status.success());
    let tkv = parse_kv(&tls_stats);
    assert!(
        tkv.get("rejected").copied().unwrap_or(0) >= 1,
        "expected TLS rejected_conns >= 1: {tls_stats:?}"
    );
    assert!(
        tkv.get("cancelled").copied().unwrap_or(0) >= 1,
        "expected TLS cancelled_on_shutdown >= 1: {tls_stats:?}"
    );
    let tls_tel = parse_obj(&fs::read_to_string(&tls_tel_path).unwrap());
    assert_clean_telemetry(&tls_tel, Some(3));
}

#[test]
fn invalid_concurrent_config_returns_err_and_closes_listener() {
    let dir = temp_dir("invalid_cfg");
    let src = r#"use std::channel
use std::http
use std::net

struct Dummy { tag: i64 }
impl http::Handler for Dummy {
    pub fn handle(mut self, mut p: @stack, _req: http::Request) -> Result[http::Response, http::HttpError] @p ! Alloc(p) {
        http::response_text(mut p, http::status_ok(), "ok")
    }
}

pub fn main() -> i64 ! Async, Net, Clock, Mem {
    pool p = StackPool::fixed(4096)
    let stop = match channel::bounded[bool](mut p, 1) {
        Ok(c) => c,
        Err(_) => return 1,
    }
    let srv = http::server(http::default_server_config())

    // 1. max_connections == 0
    let l1 = match net::listen(mut p, "127.0.0.1:0") { Ok(l) => l, Err(_) => return 2 }
    let mut c1 = http::default_concurrent_config()
    c1.max_connections = 0
    if !match srv.serve_tcp_concurrent_stats[Dummy](move l1, stop, c1, Dummy { tag: 1 }).await {
        Err(http::InvalidConfig) => true,
        _ => false,
    } {
        return 3
    }

    // 2. per_connection_bytes == 0
    let l2 = match net::listen(mut p, "127.0.0.1:0") { Ok(l) => l, Err(_) => return 4 }
    let mut c2 = http::default_concurrent_config()
    c2.per_connection_bytes = 0
    if !match srv.serve_tcp_concurrent_stats[Dummy](move l2, stop, c2, Dummy { tag: 1 }).await {
        Err(http::InvalidConfig) => true,
        _ => false,
    } {
        return 5
    }

    // 3. overflow in max_connections * per_connection_bytes
    let l3 = match net::listen(mut p, "127.0.0.1:0") { Ok(l) => l, Err(_) => return 6 }
    let mut c3 = http::default_concurrent_config()
    c3.max_connections = 1000000000
    c3.per_connection_bytes = 100000000000
    if !match srv.serve_tcp_concurrent_stats[Dummy](move l3, stop, c3, Dummy { tag: 1 }).await {
        Err(http::InvalidConfig) => true,
        _ => false,
    } {
        return 7
    }
    0
}
"#;
    let exe = build_trout_bin(&dir, "invalid_cfg", src, "cranelift");
    let tel_path = dir.join("invalid_cfg_tel.json");
    let out = Command::new(&exe)
        .env("TROUT_TELEMETRY_OUT", &tel_path)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "invalid_cfg exited {:?}\nstdout={}\nstderr={}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let tel = parse_obj(&fs::read_to_string(&tel_path).unwrap());
    assert_clean_telemetry(&tel, None);
}

#[test]
fn sim_test_concurrent_tcp_http_deterministic_and_reconciled() {
    let dir = temp_dir("sim_concurrent");
    let src = r#"use std::bytes
use std::channel
use std::clock
use std::fmt
use std::http
use std::net

struct SimHandler {
    tag: i64,
}

impl http::Handler for SimHandler {
    pub fn handle(mut self, mut p: @stack, request_msg: http::Request) -> Result[http::Response, http::HttpError] @p ! Alloc(p) {
        if request_msg.target.eq("/slow") {
            return http::response_text(mut p, http::status_ok(), "sim-slow")
        }
        http::response_text(mut p, http::status_ok(), "sim-fast")
    }
}

fn sim_srv(move listener: net::TcpListener, stop: channel::Channel[bool]) -> Result[http::ConcurrentStats, http::HttpError] ! Async, Net, Clock, Mem {
    let mut cfg = http::default_server_config()
    cfg.accept_poll_ms = 5
    cfg.read_timeout_ms = 500
    cfg.write_timeout_ms = 500
    cfg.keep_alive_timeout_ms = 500
    let mut opts = http::default_concurrent_config()
    opts.max_connections = 4
    opts.shutdown_grace_ms = 200
    let srv = http::server(cfg)
    srv.serve_tcp_concurrent_stats[SimHandler](move listener, stop, opts, SimHandler { tag: 1 }).await
}

fn sim_slow_peer(addr: Str) -> Result[bool, http::HttpError] ! Async, Net, Clock {
    pool p = StackPool::fixed(8192)
    let mut st = match net::connect(mut p, addr, 1000).await {
        Ok(s) => s,
        Err(e) => return Err(http::Closed),
    }
    let part1 = match Bytes::from_str(mut p, "GET /slow ") {
        Ok(b) => b,
        Err(_) => {
            let _ = st.close()
            return Err(http::HttpPoolFull)
        },
    }
    let _ = st.send_all(part1, 500).await
    clock::sleep_ms(40).await
    let part2 = match Bytes::from_str(mut p, "HTTP/1.1\r\nHost: sim\r\nConnection: close\r\n\r\n") {
        Ok(b) => b,
        Err(_) => {
            let _ = st.close()
            return Err(http::HttpPoolFull)
        },
    }
    let _ = st.send_all(part2, 500).await
    let mut rbuf = match Bytes::try_alloc(mut p, 512, 0) {
        Ok(b) => b,
        Err(_) => {
            let _ = st.close()
            return Err(http::HttpPoolFull)
        },
    }
    let n = match st.receive(mut rbuf, 500).await {
        Ok(v) => v,
        Err(_) => 0,
    }
    let _ = st.close()
    Ok(n > 0)
}

fn sim_fast_peer(addr: Str, stop_in: channel::Channel[bool]) -> Result[bool, http::HttpError] ! Async, Net, Clock {
    let mut stop = stop_in
    pool p = StackPool::fixed(32768)
    // Start slightly after slow peer connects, finish BEFORE slow peer wakes at 40ms.
    clock::sleep_ms(5).await
    let t_before = clock::now_ms()
    let mut st = match net::connect(mut p, addr, 1000).await {
        Ok(s) => s,
        Err(_) => {
            let _ = stop.try_send(true)
            return Err(http::Closed)
        },
    }
    let mut cbuf = http::conn_buf(mut p, 8192, http::default_limits())?
    let mut req1 = http::request_new(mut p, http::Get, "/fast")?
    let _ = req1.headers.set("Host", "sim")?
    let resp1 = http::send_request_tcp(mut p, mut st, mut cbuf, req1, 500).await?
    let mut req2 = http::request_new(mut p, http::Get, "/fast2")?
    let _ = req2.headers.set("Host", "sim")?
    let _ = req2.headers.set("Connection", "close")?
    let resp2 = http::send_request_tcp(mut p, mut st, mut cbuf, req2, 500).await?
    let _ = st.close()
    let elapsed = clock::now_ms() - t_before
    // Wait for slow peer to finish then trigger graceful shutdown.
    clock::sleep_ms(60).await
    let _ = stop.try_send(true)
    Ok(resp1.status.code == (200 as u16) && resp2.status.code == (200 as u16) && elapsed < 30)
}

fn sim_clients(addr: Str, stop: channel::Channel[bool]) -> Result[bool, http::HttpError] ! Async, Net, Clock {
    let mut t = TaskPool::fixed(2)
    let res = async scope(mut t) |s| {
        let a = s.spawn(sim_slow_peer(addr))
        let b = s.spawn(sim_fast_peer(addr, stop))
        s.try_join(a, b).await
    }
    match res {
        Ok((ok_a, ok_b)) => Ok(ok_a && ok_b),
        Err(e) => Err(e),
    }
}

@sim_test
fn sim_concurrent_tcp_http_mixed_peers() ! Async, Net, Clock, Mem {
    pool p = StackPool::fixed(4096)
    let listener = match net::listen(mut p, "127.0.0.1:0") {
        Ok(l) => l,
        Err(_) => {
            assert(false)
            return
        },
    }
    let mut abuf = match Bytes::try_alloc(mut p, 64, 0) {
        Ok(b) => b,
        Err(_) => {
            let _ = listener.close()
            assert(false)
            return
        },
    }
    let alen = match listener.local_addr(mut abuf) {
        Ok(n) => n,
        Err(_) => {
            let _ = listener.close()
            assert(false)
            return
        },
    }
    let view = match bytes::slice(abuf, 0, alen) {
        Some(v) => v,
        None => {
            let _ = listener.close()
            assert(false)
            return
        },
    }
    let addr = match Str::from_bytes(mut p, view) {
        Ok(s) => s,
        Err(_) => {
            let _ = listener.close()
            assert(false)
            return
        },
    }
    let stop_srv = match channel::bounded[bool](mut p, 1) {
        Ok(c) => c,
        Err(_) => {
            let _ = listener.close()
            assert(false)
            return
        },
    }
    let stop_cli = stop_srv
    let mut tasks = TaskPool::fixed(2)
    let joined = async scope(mut tasks) |s| {
        let srv = s.spawn(sim_srv(move listener, stop_srv))
        let cli = s.spawn(sim_clients(addr, stop_cli))
        s.try_join(srv, cli).await
    }
    assert(match joined {
        Ok((st, ok)) => st.served_requests == 3 && st.accepted_conns == 2 && st.cancelled_on_shutdown == 0 && ok,
        Err(_) => false,
    })
}
"#;
    let file = dir.join("sim_concurrent_http.tr");
    fs::write(&file, src).unwrap();

    let mut sim_snapshots = Vec::new();
    for i in 0..2 {
        let tel_path = dir.join(format!("sim_tel_{i}.json"));
        let out = Command::new(trout_bin())
            .env("TROUT_CACHE_DIR", dir.join("cache"))
            .env("TROUT_TELEMETRY_OUT", &tel_path)
            .args(["test", "--backend", "cranelift", "--seed", "42"])
            .arg(&file)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "sim_test run {i} failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        let tel = parse_obj(&fs::read_to_string(&tel_path).unwrap());
        assert_eq!(as_str(&tel, "time_domain"), "sim", "{tel:?}");
        assert!(as_bool(&tel, "reconciled"), "{tel:?}");
        assert_eq!(as_int(&tel, "live_tasks"), 0, "{tel:?}");
        assert_eq!(as_int(&tel, "handles_live"), 0, "{tel:?}");
        let sim_elapsed = match tel.get("sim_time") {
            Some(JsonVal::Object(m)) => as_int(m, "elapsed_ns"),
            other => panic!("expected sim_time object, got {other:?}"),
        };
        assert!(sim_elapsed > 0, "expected non-zero virtual time: {tel:?}");
        sim_snapshots.push((
            sim_elapsed,
            as_int(&tel, "tasks_admitted"),
            as_int(&tel, "slots_reclaimed"),
            as_int(&tel, "poll_count"),
            as_int(&tel, "wakeups"),
        ));
    }
    assert_eq!(
        sim_snapshots[0], sim_snapshots[1],
        "deterministic @sim_test telemetry diverged across identical seeds"
    );
}
