#[path = "wasm_support/mod.rs"]
mod wasm_support;

use rustls::pki_types::pem::PemObject;
use std::{
    fs,
    net::TcpListener as StdTcpListener,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};
use trout_check::TargetProfile;
use trout_core::JsonVal;
use trout_llvm::emit_llvm_ir_for_target;
use trout_lsp::json_rpc::parse_json;
use trout_mir::lower_to_mir;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("trout_net_ipv6_{tag}_{}_{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

const NATIVE_NET_PROGRAM: &str = r#"
use std::env
use std::fs
use std::net
use std::tls

// Preserve assertion traps, but identify the operation on hosts where we
// cannot inspect the process directly.
fn expect_true(operation: Str, ok: bool) ! IO {
    if !ok {
        println(operation)
    }
    assert(ok)
}

fn expect_value(operation: Str, actual: i64, expected: i64) ! IO {
    if actual != expected {
        println(operation)
        println(actual)
        println(expected)
    }
    assert_eq(actual, expected)
}

fn run_native(lo_iface: Str, zone_str: Str, ca_path: Str, cert_path: Str, key_path: Str) -> Result[i64, net::NetError] ! Async, Net, Rand, Clock, FS, IO {
    pool p = StackPool::fixed(65536)

    // 1. Typed IPv6 RFC 4291/5952 + scope_id resolution via the OS interface name
    let zone_id = net::resolve_scope_id(lo_iface)?
    expect_true("loopback interface index", zone_id > (0 as u32))
    let parsed_ll = net::parse_socket_addr(zone_str)?
    expect_true("zone address family", parsed_ll.is_ipv6())
    expect_value("zone address port", parsed_ll.port() as i64, 8080)
    expect_value("zone interface index", parsed_ll.scope_id() as i64, zone_id as i64)

    // 2. Native DNS resolution for localhost (returns IPv6 and/or IPv4)
    let resolved = net::resolve(mut p, "localhost", 443 as u16, 2000).await?
    expect_true("localhost address count", resolved.len >= 1)
    let mut saw_loopback = false
    for i in 0..resolved.len {
        expect_value("localhost service port", resolved[i].port() as i64, 443)
        if resolved[i].ip().is_loopback() {
            saw_loopback = true
        }
    }
    expect_true("localhost loopback address", saw_loopback)

    // 3. Native IPv6 TCP loopback: local_addr/peer_addr, set_nodelay, 8 KiB read_until, shutdown(Write)
    let mut l6 = net::listen_addr(mut p, net::socket_addr_v6(net::ipv6_localhost(), 0 as u16, 0 as u32))?
    let l6_addr = l6.local_socket_addr()?
    expect_true("listener family", l6_addr.is_ipv6())
    expect_true("listener port", l6_addr.port() > (0 as u16))

    let mut c6 = net::connect_addr(mut p, l6_addr, 2000).await?
    let mut s6 = l6.accept(mut p, 2000).await?

    let c6_local = c6.local_socket_addr()?
    let c6_peer = c6.peer_socket_addr()?
    let s6_peer = s6.peer_socket_addr()?
    expect_true("client family", c6_local.is_ipv6())
    expect_true("client peer matches listener", c6_peer.eq(l6_addr))
    expect_true("accepted peer matches client", s6_peer.eq(c6_local))

    let mut raw_addr = match Bytes::try_alloc(mut p, 64, 0) {
        Ok(b) => b,
        Err(_) => return Err(net::NetPoolFull),
    }
    let n_local = c6.local_addr(mut raw_addr)?
    expect_true("local endpoint length", n_local > 0)
    let n_peer = c6.peer_addr(mut raw_addr)?
    expect_true("peer endpoint length", n_peer > 0)

    let _ = c6.set_nodelay(true)?
    let _ = s6.set_nodelay(true)?

    // Send an 8192-byte frame terminated by "\r\n" followed by trailing "TAIL" bytes.
    let mut big = match Bytes::try_alloc(mut p, 8198, 65) {
        Ok(b) => b,
        Err(_) => return Err(net::NetPoolFull),
    }
    big[8192] = 13 as u8
    big[8193] = 10 as u8
    big[8194] = 84 as u8
    big[8195] = 65 as u8
    big[8196] = 73 as u8
    big[8197] = 76 as u8
    expect_value("send frame", c6.send_all(big, 2000).await?, 8198)

    let delim = match Bytes::from_str(mut p, "\r\n") {
        Ok(b) => b,
        Err(_) => return Err(net::NetPoolFull),
    }
    let frame = s6.read_until(mut p, delim, 9000, 2000).await?
    expect_value("frame length", frame.len, 8194)
    expect_value("first data byte", core::octet(frame, 0), 65)
    expect_value("last data byte", core::octet(frame, 8191), 65)
    expect_value("delimiter CR", core::octet(frame, 8192), 13)
    expect_value("delimiter LF", core::octet(frame, 8193), 10)

    // Verify trailing "TAIL" was preserved untouched!
    let mut tail = match Bytes::try_alloc(mut p, 4, 0) {
        Ok(b) => b,
        Err(_) => return Err(net::NetPoolFull),
    }
    expect_value("receive tail", s6.receive_exact(mut tail, 2000).await?, 4)
    expect_value("tail T", core::octet(tail, 0), 84)
    expect_value("tail A", core::octet(tail, 1), 65)
    expect_value("tail I", core::octet(tail, 2), 73)
    expect_value("tail L", core::octet(tail, 3), 76)

    // Half-close write on client -> server sees EOF (0), server still writes "OK" back!
    let _ = c6.shutdown(net::Write)?
    expect_value("EOF after half-close", s6.receive(mut tail, 2000).await?, 0)
    expect_value("send acknowledgement", s6.send_text("OK", 2000).await?, 2)
    let mut ack = match Bytes::try_alloc(mut p, 2, 0) {
        Ok(b) => b,
        Err(_) => return Err(net::NetPoolFull),
    }
    expect_value("receive acknowledgement", c6.receive_exact(mut ack, 2000).await?, 2)
    expect_value("acknowledgement O", core::octet(ack, 0), 79)
    expect_value("acknowledgement K", core::octet(ack, 1), 75)
    expect_true("close client", c6.close())
    expect_true("close accepted stream", s6.close())
    expect_true("close listener", l6.close())

    // 4. Native IPv6 UDP loopback with typed addresses
    let mut u_rx = net::udp_bind_addr(mut p, net::socket_addr_v6(net::ipv6_localhost(), 0 as u16, 0 as u32))?
    let mut u_tx = net::udp_bind_addr(mut p, net::socket_addr_v6(net::ipv6_localhost(), 0 as u16, 0 as u32))?
    let u_rx_addr = u_rx.local_socket_addr()?
    let u_tx_addr = u_tx.local_socket_addr()?
    let ping = match Bytes::from_str(mut p, "v6udp") {
        Ok(b) => b,
        Err(_) => return Err(net::NetPoolFull),
    }
    expect_value("send datagram", u_tx.send_to_addr(u_rx_addr, ping, 2000).await?, 5)
    let mut u_buf = match Bytes::try_alloc(mut p, 16, 0) {
        Ok(b) => b,
        Err(_) => return Err(net::NetPoolFull),
    }
    expect_value("receive datagram", u_rx.recv_from(mut u_buf, 2000).await?, 5)
    let sender = u_rx.sender_socket_addr()?
    expect_true("datagram sender matches local endpoint", sender.eq(u_tx_addr))
    expect_true("close UDP receiver", u_rx.close())
    expect_true("close UDP sender", u_tx.close())

    // 5. Native IPV6_V6ONLY = true vs false (dual-stack)
    let v6_only_opts = net::listen_options().set_only_v6(true).set_reuse_addr(true)
    let mut l_only = net::listen_addr_with(mut p, net::socket_addr_v6(net::ipv6_unspecified(), 0 as u16, 0 as u32), v6_only_opts)?
    let only_port = l_only.local_socket_addr()?.port()
    expect_true("IPv6-only listener rejects IPv4", match net::connect_addr(mut p, net::socket_addr_v4(net::ipv4_localhost(), only_port), 500).await {
        Err(_) => true,
        Ok(s) => {
            let _ = s.close()
            false
        },
    })
    expect_true("close IPv6-only listener", l_only.close())

    let dual_opts = net::listen_options().set_only_v6(false).set_reuse_addr(true)
    let mut l_dual = net::listen_addr_with(mut p, net::socket_addr_v6(net::ipv6_unspecified(), 0 as u16, 0 as u32), dual_opts)?
    let dual_port = l_dual.local_socket_addr()?.port()
    let mut c_v4 = net::connect_addr(mut p, net::socket_addr_v4(net::ipv4_localhost(), dual_port), 2000).await?
    let mut s_v4 = l_dual.accept(mut p, 2000).await?
    expect_true("dual-stack peer family", s_v4.peer_socket_addr()?.is_ipv6())
    expect_true("close IPv4 client", c_v4.close())
    expect_true("close dual-stack stream", s_v4.close())
    expect_true("close dual-stack listener", l_dual.close())

    // 6. Native IPv6 TLS 1.3 loopback + TlsStream::local_addr / peer_addr / set_nodelay
    let mut tls_l = match tls::listen_from_files(mut p, "[::1]:0", cert_path, key_path, tls::PreferHybrid) {
        Ok(l) => l,
        Err(_) => return Ok(61),
    }
    let mut tls_addr_buf = match Bytes::try_alloc(mut p, 64, 0) {
        Ok(b) => b,
        Err(_) => return Ok(62),
    }
    let tls_addr_n = match tls::listener_addr(tls_l, mut tls_addr_buf) {
        Ok(n) => n,
        Err(_) => return Ok(63),
    }
    let tls_addr_view = match core::view(tls_addr_buf, 0, tls_addr_n) {
        Some(v) => v,
        None => return Ok(64),
    }
    let tls_addr_str = match Str::from_bytes(mut p, tls_addr_view) {
        Ok(s) => s,
        Err(_) => return Ok(65),
    }
    let root_der = match fs::read_file(mut p, ca_path) {
        Ok(b) => b,
        Err(_) => return Ok(66),
    }
    let mut tasks = TaskPool::fixed(4)
    let tls_res = async scope(mut tasks) |s| {
        let a = s.spawn(tls_client_task(tls_addr_str, root_der))
        let b = s.spawn(tls_server_task(mut tls_l))
        s.try_join(a, b).await
    }
    let tls_ok = match tls_res {
        Ok((ca, cb)) => ca && cb,
        Err(code) => return Ok(100 + code),
    }
    expect_true("TLS tasks completed", tls_ok)
    expect_true("close TLS listener", tls::close_listener(move tls_l))

    Ok(0)
}

fn tls_client_task(addr: Str, root_der: Bytes) -> Result[bool, i64] ! Async, Net, Rand, Clock {
    pool cp = StackPool::fixed(32768)
    let mut st = match tls::connect_with_root(mut cp, addr, "localhost", root_der, tls::PreferHybrid, 5000).await {
        Ok(s) => s,
        Err(_) => return Err(1),
    }
    let mut abuf = match Bytes::try_alloc(mut cp, 64, 0) {
        Ok(b) => b,
        Err(_) => return Err(2),
    }
    let ln = match st.local_addr(mut abuf) {
        Ok(n) => n,
        Err(_) => return Err(3),
    }
    let pn = match st.peer_addr(mut abuf) {
        Ok(n) => n,
        Err(_) => return Err(4),
    }
    if ln <= 0 || pn <= 0 {
        return Err(5)
    }
    let _ = match st.set_nodelay(true) {
        Ok(v) => v,
        Err(_) => return Err(6),
    }
    let msg = match Bytes::from_str(mut cp, "tls6") {
        Ok(b) => b,
        Err(_) => return Err(7),
    }
    let _ = match tls::send_all(mut st, msg, 5000).await {
        Ok(n) => n,
        Err(_) => return Err(8),
    }
    let _ = match tls::close(move st, 5000).await {
        Ok(v) => v,
        Err(_) => return Err(9),
    }
    Ok(true)
}

fn tls_server_task(mut listener: tls::TlsListener) -> Result[bool, i64] ! Async, Net, Rand, Clock {
    pool sp = StackPool::fixed(32768)
    let mut st = match tls::accept(mut sp, mut listener, 5000).await {
        Ok(s) => s,
        Err(_) => return Err(11),
    }
    let mut abuf = match Bytes::try_alloc(mut sp, 64, 0) {
        Ok(b) => b,
        Err(_) => return Err(12),
    }
    let pn = match tls::peer_addr(st, mut abuf) {
        Ok(n) => n,
        Err(_) => return Err(13),
    }
    if pn <= 0 {
        return Err(14)
    }
    let mut buf = match Bytes::try_alloc(mut sp, 16, 0) {
        Ok(b) => b,
        Err(_) => return Err(15),
    }
    // Stream reads may split a TLS record. Require the full payload.
    let mut used = 0
    while used < 4 {
        let mut tail = match core::view(buf, used, 4) {
            Some(v) => v,
            None => return Err(15),
        }
        let n = match tls::receive(mut st, mut tail, 5000).await {
            Ok(k) => k,
            Err(_) => return Err(16),
        }
        if n <= 0 {
            return Err(16)
        }
        used += n
    }
    if used != 4 || core::octet(buf, 0) != 116 || core::octet(buf, 1) != 108 || core::octet(buf, 2) != 115 || core::octet(buf, 3) != 54 {
        return Err(17)
    }
    let _ = match tls::close(move st, 5000).await {
        Ok(v) => v,
        Err(_) => return Err(18),
    }
    Ok(true)
}

fn main() -> i64 ! Async, Net, Rand, Clock, FS, Env, IO {
    pool ep = StackPool::fixed(8192)
    let argv = match env::args(mut ep, 2048) {
        Ok(a) => a,
        Err(_) => return 1,
    }
    if argv.len < 6 {
        return 2
    }
    match run_native(argv[1], argv[2], argv[3], argv[4], argv[5]).await {
        Ok(v) => v,
        Err(_) => 9,
    }
}
"#;

const SIM_NET_PROGRAM: &str = r#"
use std::net

fn exercise_sim_net() -> Result[i64, net::NetError] ! Async, Net {
    pool p = StackPool::fixed(32768)

    // 1. Mocked DNS: AAAA + A, timeout, NXDOMAIN
    let _ = net::sim_dns_set("service.mesh", net::IpV6(net::ipv6_localhost()))?
    let _ = net::sim_dns_add("service.mesh", net::IpV4(net::ipv4_localhost()))?
    let addrs = net::resolve(mut p, "service.mesh", 4501 as u16, 20).await?
    assert_eq(addrs.len, 2)
    assert(addrs[0].is_ipv6())
    assert(addrs[1].is_ipv4())

    // 2. Dual-stack listener + 4 KiB read_until (must NOT do 1 syscall per byte!)
    let dual = net::listen_options().set_only_v6(false).set_reuse_addr(true)
    let mut l = net::listen_addr_with(mut p, net::socket_addr_v6(net::ipv6_unspecified(), 4501 as u16, 0 as u32), dual)?
    let mut c = net::connect_addr(mut p, addrs[1], 20).await?
    let mut s = l.accept(mut p, 20).await?
    let _ = c.set_nodelay(true)?

    let mut payload = match Bytes::try_alloc(mut p, 4102, 88) {
        Ok(b) => b,
        Err(_) => return Err(net::NetPoolFull),
    }
    payload[4096] = 13 as u8
    payload[4097] = 10 as u8
    payload[4098] = 84 as u8
    payload[4099] = 65 as u8
    payload[4100] = 73 as u8
    payload[4101] = 76 as u8
    assert_eq(c.send_all(payload, 20).await?, 4102)

    let delim = match Bytes::from_str(mut p, "\r\n") {
        Ok(b) => b,
        Err(_) => return Err(net::NetPoolFull),
    }
    let frame = s.read_until(mut p, delim, 5000, 20).await?
    assert_eq(frame.len, 4098)
    assert_eq(core::octet(frame, 0), 88)
    assert_eq(core::octet(frame, 4095), 88)
    let mut tail = match Bytes::try_alloc(mut p, 4, 0) {
        Ok(b) => b,
        Err(_) => return Err(net::NetPoolFull),
    }
    assert_eq(s.receive_exact(mut tail, 20).await?, 4)
    assert_eq(core::octet(tail, 0), 84)
    assert_eq(core::octet(tail, 3), 76)

    let _ = c.shutdown(net::Write)?
    assert_eq(s.receive(mut tail, 20).await?, 0)
    assert(c.close())
    assert(s.close())
    assert(l.close())

    // 3. Dual-stack UDP virtual socket
    let mut urx = net::udp_bind_addr_with(mut p, net::socket_addr_v6(net::ipv6_unspecified(), 4502 as u16, 0 as u32), dual)?
    let mut utx = net::udp_bind_addr(mut p, net::socket_addr_v4(net::ipv4_localhost(), 0 as u16))?
    let dgram = match Bytes::from_str(mut p, "dual") {
        Ok(b) => b,
        Err(_) => return Err(net::NetPoolFull),
    }
    assert_eq(utx.send_to_addr(net::socket_addr_v4(net::ipv4_localhost(), 4502 as u16), dgram, 20).await?, 4)
    assert_eq(urx.recv_from(mut tail, 20).await?, 4)
    assert(urx.sender_socket_addr()?.is_ipv6())
    assert(urx.close())
    assert(utx.close())

    // 4. DNS timeout and NXDOMAIN
    let _ = net::sim_dns_timeout("hang.mesh")?
    assert(match net::resolve(mut p, "hang.mesh", 80 as u16, 15).await {
        Err(net::TimedOut) => true,
        _ => false,
    })
    let _ = net::sim_dns_clear("service.mesh")?
    assert(match net::resolve(mut p, "service.mesh", 4501 as u16, 10).await {
        Err(net::AddrNotAvailable) => true,
        _ => false,
    })

    Ok(0)
}

@sim_test
fn sim_ipv6_net_full() ! Async, Net {
    assert_eq(match exercise_sim_net().await {
        Ok(v) => v,
        Err(_) => -1,
    }, 0)
}
"#;

#[test]
fn native_ipv6_tcp_udp_tls_dual_stack_dns_and_multikb_read_until_on_both_backends() {
    if StdTcpListener::bind("[::1]:0").is_err() {
        eprintln!("skipping native IPv6 test: host does not support [::1]");
        return;
    }
    let dir = temp_dir("native");
    let src = dir.join("main.tr");
    fs::write(&src, NATIVE_NET_PROGRAM).unwrap();

    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tls");
    let ca_der = rustls::pki_types::CertificateDer::from_pem_file(fixtures.join("ca.pem")).unwrap();
    let ca_path = dir.join("ca.der");
    fs::write(&ca_path, ca_der.as_ref()).unwrap();
    let cert_path = fixtures.join("server.der");
    let key_path = fixtures.join("server-key.der");
    // Windows uses a localized interface name. Keep Unix independent of
    // interface enumeration, which can be blocked inside containers.
    #[cfg(not(windows))]
    let lo_iface = if cfg!(target_os = "macos") {
        "lo0"
    } else {
        "lo"
    };
    #[cfg(windows)]
    let lo_iface = &if_addrs::get_if_addrs()
        .unwrap()
        .into_iter()
        .find(|iface| iface.ip() == std::net::Ipv6Addr::LOCALHOST)
        .expect("IPv6 loopback interface")
        .name;
    let zone = format!("[fe80::1%{lo_iface}]:8080");

    let cli = env!("CARGO_BIN_EXE_trout");
    for backend in ["cranelift", "llvm"] {
        let exe = dir
            .join(format!("net_{backend}"))
            .with_extension(std::env::consts::EXE_EXTENSION);
        let mut cmd = Command::new(cli);
        cmd.args(["build", "--bin", "--backend", backend]);
        if backend == "llvm" {
            cmd.arg("--release");
        }
        let build = cmd.arg("-o").arg(&exe).arg(&src).output().unwrap();
        assert!(
            build.status.success(),
            "{backend} build failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&build.stdout),
            String::from_utf8_lossy(&build.stderr)
        );
        let run = Command::new(&exe)
            .args([
                lo_iface,
                &zone,
                ca_path.to_str().unwrap(),
                cert_path.to_str().unwrap(),
                key_path.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert_eq!(
            run.status.code(),
            Some(0),
            "{backend} run failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn sim_test_dual_stack_dns_and_buffered_read_until_trace_parity() {
    let dir = temp_dir("sim");
    let src = dir.join("sim.tr");
    fs::write(&src, SIM_NET_PROGRAM).unwrap();
    let cli = env!("CARGO_BIN_EXE_trout");

    let mut traces = Vec::new();
    for backend in ["cranelift", "llvm"] {
        let mut cmd = Command::new(cli);
        cmd.args([
            "test",
            "--json",
            "--trace",
            "--seed",
            "110",
            "--backend",
            backend,
        ]);
        if backend == "llvm" {
            cmd.arg("--release");
        }
        let out = cmd.arg(&src).output().unwrap();
        assert!(
            out.status.success(),
            "{backend} sim_test failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let JsonVal::Object(report) =
            parse_json(std::str::from_utf8(&out.stdout).unwrap()).unwrap()
        else {
            panic!("expected JSON object report");
        };
        let JsonVal::Array(tests) = &report["tests"] else {
            panic!("missing tests array");
        };
        let [JsonVal::Object(test)] = tests.as_slice() else {
            panic!("expected 1 test result: {tests:?}");
        };
        assert_eq!(test["deterministic"], JsonVal::Bool(true));
        let JsonVal::Array(trace) = &test["trace"] else {
            panic!("missing trace");
        };
        for expected in [
            "net.NetListenOpts",
            "net.NetUdpBindOpts",
            "net.NetResolve",
            "net.NetPeek",
            "net.NetShutdown",
            "net.NetSetNodelay",
        ] {
            assert!(
                trace
                    .iter()
                    .any(|e| matches!(e, JsonVal::Str(s) if s.contains(expected))),
                "{backend} trace missing {expected}"
            );
        }
        // Prove 4098-byte read_until does NOT perform 1 recv/peek syscall per byte!
        let recv_and_peek_events = trace
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    JsonVal::Str(s) if s.contains("net.NetPeek") || s.contains("net.NetRecv")
                )
            })
            .count();
        assert!(
            recv_and_peek_events < 16,
            "{backend} read_until performed too many recv/peek calls ({recv_and_peek_events}); expected buffered/peek framing"
        );
        traces.push(trace.clone());
    }
    assert_eq!(
        traces[0], traces[1],
        "Cranelift and LLVM replay traces must be bit-identical"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn net_resolve_effect_and_tcp_stream_linear_handle_enforcement() {
    let dir = temp_dir("negative");
    let cli = env!("CARGO_BIN_EXE_trout");

    // 1. net::resolve requires ! Async
    let no_async = dir.join("no_async.tr");
    fs::write(
        &no_async,
        "use std::net\nfn bad(mut p: @stack) ! Net, Alloc(p) {\n    let _ = net::resolve(mut p, \"localhost\", 80 as u16, 100)\n}\n",
    )
    .unwrap();
    let out = Command::new(cli)
        .args(["check"])
        .arg(&no_async)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "expected net::resolve without ! Async to fail"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("E0316"), "expected E0316, got: {stderr}");

    // 2. TcpStream::shutdown after move/close fails with E0320
    let uam = dir.join("uam.tr");
    fs::write(
        &uam,
        "use std::net\nfn bad(mut p: @stack) ! Async, Net, Alloc(p) {\n    let mut s = match net::connect(mut p, \"127.0.0.1:80\", 10).await { Ok(v) => v, Err(_) => return }\n    let _ = s.close()\n    let _ = s.shutdown(net::Write)\n}\n",
    )
    .unwrap();
    let out = Command::new(cli)
        .args(["check"])
        .arg(&uam)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "expected use-after-move shutdown to fail"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("E0320"), "expected E0320, got: {stderr}");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn wasi_preview1_llvm_ir_and_optional_live_execution() {
    let dir = temp_dir("wasi_net");
    let src = dir.join("main.tr");
    fs::write(
        &src,
        format!("{SIM_NET_PROGRAM}\nfn main() -> i64 ! Async, Net {{ match exercise_sim_net().await {{ Ok(v) => v, Err(_) => 1 }} }}\n"),
    )
    .unwrap();
    fs::write(
        dir.join("trout.toml"),
        "[package]\nname = \"wasi_net\"\nentry = \"main.tr\"\n",
    )
    .unwrap();

    let project = trout_check::resolve_project(&dir).unwrap();
    let files: Vec<_> = project.files.into_iter().map(|(_, _, file)| file).collect();
    let mir = lower_to_mir("wasi_net", &files, &Default::default()).unwrap();
    let ir = emit_llvm_ir_for_target(&mir, TargetProfile::WASM32_WASIP1);
    assert!(
        ir.contains("target triple = \"wasm32-wasip1\""),
        "missing wasm32-wasip1 target triple"
    );
    assert!(ir.contains("trout_rt_net_input"));
    assert!(ir.contains("trout_rt_net_output"));

    if wasm_support::available(TargetProfile::WASM32_WASIP1)
        && wasm_support::runtime_available(TargetProfile::WASM32_WASIP1)
    {
        let cli = env!("CARGO_BIN_EXE_trout");
        let test_out = Command::new(cli)
            .args(["test", "--target", "wasm32-wasip1"])
            .arg(&src)
            .output()
            .unwrap();
        assert!(
            test_out.status.success(),
            "wasm32-wasip1 sim_test failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&test_out.stdout),
            String::from_utf8_lossy(&test_out.stderr)
        );
    }

    let _ = fs::remove_dir_all(&dir);
}
