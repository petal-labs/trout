//! Same resource and status-code contract on all supported native hosts.
#![cfg(any(unix, windows))]

use rustls::pki_types::{CertificateDer, pem::PemObject};
use std::io::Write;
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::time::{Duration, Instant};
use trout_runtime::standard_io::{FileTable, IO_PENDING, Op};

const OWNER: usize = 64;
const DEADLINE: i64 = 5000;
struct Host(FileTable);

impl Host {
    fn new() -> Self {
        let mut host = Self(FileTable::default());
        host.0.enable_telemetry(true);
        host.timeout(DEADLINE);
        host
    }

    fn input(&mut self, op: Op, data: &[u8], id: i64) -> i64 {
        self.0.input(op as i64, data, id, OWNER)
    }

    fn output(&mut self, op: Op, data: &mut [u8], id: i64) -> i64 {
        self.0.output(op as i64, data, id)
    }

    fn timeout(&mut self, millis: i64) {
        assert_eq!(self.input(Op::NetTimeout, &[], millis), 0);
    }

    fn local(&mut self, id: i64) -> String {
        let mut addr = [0; 96];
        let n = self.output(Op::NetLocal, &mut addr, id);
        assert!(n > 0, "address of {id} returned {n}");
        String::from_utf8(addr[..n as usize].to_owned()).unwrap()
    }

    fn close(&mut self, id: i64) {
        assert_eq!(self.input(Op::NetClose, &[], id), 0);
    }

    fn release(&mut self) {
        self.0.release(OWNER, 1);
        assert_eq!(self.0.active(), 0);
        let t = self.0.telemetry_snapshot();
        assert!(t.is_reconciled());
        assert_eq!(t.outstanding_io_current, 0);
        assert_eq!(t.cancellations_acked, t.cancellations_requested);
        assert_eq!(t.handles_live, 0);
    }
}

#[test]
fn a_connect_deadline_never_returns_a_pending_socket_as_connected() {
    // Reserve a loopback port without listening. This avoids a race with
    // another process claiming the port between closing and connecting.
    let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    let local: SocketAddr = "127.0.0.1:0".parse().unwrap();
    socket.bind(&local.into()).unwrap();
    let addr = socket.local_addr().unwrap().as_socket().unwrap();
    let mut h = Host::new();
    h.timeout(25);
    let result = h.input(Op::NetConnect, addr.to_string().as_bytes(), 0);
    // A host may report refusal immediately or retry until the deadline.
    assert!(
        matches!(result, -14 | -3),
        "unexpected connect result {result}"
    );
    assert_eq!(h.0.active(), 0);
    h.release();
}

#[test]
fn ipv4_and_ipv6_connect_partial_reads_half_close_timeout_and_handle_reuse() {
    let mut h = Host::new();
    for bind in ["127.0.0.1:0", "[::1]:0"] {
        let listener = h.input(Op::NetListen, bind.as_bytes(), 0);
        let addr = h.local(listener);
        for _ in 0..16 {
            let client = h.input(Op::NetConnect, addr.as_bytes(), 0);
            assert!(client > 0, "connect {addr} returned {client}");
            let server = h.input(Op::NetAccept, &[], listener);
            assert!(server > 0);
            h.timeout(3);
            assert_eq!(h.output(Op::NetRecv, &mut [0; 1], server), -3);
            h.timeout(DEADLINE);
            assert_eq!(h.input(Op::NetSend, b"a\0b", client), 3);
            assert_eq!(h.input(Op::NetShutdown, &1i64.to_le_bytes(), client), 0);
            for expected in b"a\0b" {
                let mut b = [0];
                assert_eq!(h.output(Op::NetRecv, &mut b, server), 1);
                assert_eq!(b[0], *expected);
            }
            assert_eq!(h.output(Op::NetRecv, &mut [0; 1], server), 0);
            assert_eq!(h.input(Op::NetSend, b"!", server), 1);
            assert_eq!(h.output(Op::NetRecv, &mut [0; 1], client), 1);
            h.close(server);
            h.close(client);
        }
        h.close(listener);
        assert_eq!(h.input(Op::NetAccept, &[], listener), -10);
        h.release();
    }
}

#[test]
fn ready_datagram_wakes_beside_cancelled_accept_and_listener_can_be_reused() {
    let mut h = Host::new();
    let listener = h.input(Op::NetListen, b"127.0.0.1:0", 0);
    let target = h.local(listener);
    let socket = h.input(Op::NetUdpBind, b"127.0.0.1:0", 0);
    let endpoint = h.local(socket);
    let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
    for _ in 0..32 {
        assert_eq!(h.input(Op::ScopeBegin, &[], 2), 0);
        assert_eq!(h.input(Op::ScopeTask, &[], 0), 0);
        h.timeout(DEADLINE);
        assert_eq!(h.input(Op::NetAccept, &[], listener), IO_PENDING);
        assert_eq!(h.input(Op::ScopeTask, &[], 1), 0);
        h.timeout(DEADLINE);
        let mut data = [0; 2];
        assert_eq!(h.output(Op::NetRecvFrom, &mut data, socket), IO_PENDING);
        sender.send_to(b"ok", &endpoint).unwrap();
        let start = Instant::now();
        assert_eq!(h.input(Op::ScopeWait, &[], 0), 0);
        assert!(start.elapsed() < Duration::from_secs(3));
        assert_eq!(h.input(Op::ScopeTask, &[], 1), 0);
        assert_eq!(h.output(Op::NetRecvFrom, &mut data, socket), 2);
        assert_eq!(&data, b"ok");
        assert_eq!(h.input(Op::ScopeEnd, &[], 0), -1);
        assert_eq!(h.input(Op::ScopeCancel, &[], 0), 0);
        assert_eq!(h.input(Op::ScopeEnd, &[], 0), 0);
        let client = h.input(Op::NetConnect, target.as_bytes(), 0);
        let accepted = h.input(Op::NetAccept, &[], listener);
        h.close(accepted);
        h.close(client);
    }
    h.release();
}

#[test]
fn loopback_dns_interfaces_udp_and_platform_capabilities() {
    let mut h = Host::new();
    assert_eq!(h.input(Op::NetResolveHost, b"localhost", 443), 0);
    let mut records = [0; 24 * 16];
    let n = h.output(Op::NetResolve, &mut records, 0);
    assert!(n >= 24 && n % 24 == 0);
    assert_eq!(&records[2..4], &443u16.to_be_bytes());
    let n = h.input(Op::NetInterfacesSize, &[], 0);
    match if_addrs::get_if_addrs() {
        // Linux containers can explicitly deny getifaddrs via the netlink policy.
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => assert_eq!(n, -11),
        result => {
            assert!(result.unwrap().iter().any(|iface| iface.ip().is_loopback()));
            assert!(n > 4, "interface size {n}");
            let mut interfaces = vec![0; n as usize];
            assert_eq!(h.output(Op::NetInterfaces, &mut interfaces, 0), n);
            assert!(interfaces.windows(5).any(|addr| addr == [4, 127, 0, 0, 1]));
        }
    }
    for bind in ["127.0.0.1:0", "[::1]:0"] {
        let socket = h.input(Op::NetUdpBind, bind.as_bytes(), 0);
        let target = h.local(socket);
        let peer: SocketAddr = target.parse().unwrap();
        let select = if peer.is_ipv4() {
            Op::NetMulticastLoopV4
        } else {
            Op::NetMulticastLoopV6
        };
        assert_eq!(h.input(select, &1i64.to_le_bytes(), socket), 0);
        assert_eq!(h.input(Op::NetTarget, target.as_bytes(), socket), 0);
        assert_eq!(h.input(Op::NetSendTo, b"abc", socket), 3);
        let mut data = [0; 3];
        assert_eq!(h.output(Op::NetRecvFrom, &mut data, socket), 3);
        assert_eq!(&data, b"abc");
    }
    #[cfg(windows)]
    for op in [
        Op::NetUnixListen,
        Op::NetUnixConnect,
        Op::SignalWait,
        Op::SignalListen,
    ] {
        assert_eq!(h.input(op, b"socket", 2), -4);
    }
    h.release();
}

#[test]
fn tls_listener_survives_malformed_client_rejects_wrong_name_and_serves_http() {
    const CERT: &[u8] = include_bytes!("../../trout-cli/tests/fixtures/tls/server.der");
    const KEY: &[u8] = include_bytes!("../../trout-cli/tests/fixtures/tls/server-key.der");
    const ROOT: &[u8] = include_bytes!("../../trout-cli/tests/fixtures/tls/ca.pem");
    const REQUEST: &[u8] = b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n";
    const RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
    let mut h = Host::new();
    let listener = h.input(Op::TlsPrepareListener, b"127.0.0.1:0", 0);
    assert!(listener > 0);
    assert_eq!(h.input(Op::TlsCert, CERT, listener), 0);
    assert_eq!(h.input(Op::TlsKey, KEY, listener), 0);
    let addr = h.local(listener);
    let mut invalid = TcpStream::connect(&addr).unwrap();
    invalid.write_all(REQUEST).unwrap();
    assert_eq!(h.input(Op::TlsAccept, &[], listener), -7);
    drop(invalid);
    assert_eq!(h.0.active(), 1);
    for name in ["wrong.invalid", "localhost"] {
        std::thread::scope(|s| {
            let client = s.spawn(|| {
                let mut c = Host::new();
                let root = CertificateDer::from_pem_slice(ROOT).unwrap();
                let session = c.input(Op::TlsRoot, &root, 0);
                assert!(session > 0);
                assert_eq!(c.input(Op::TlsName, name.as_bytes(), session), 0);
                let status = c.input(Op::TlsConnect, addr.as_bytes(), session);
                if name == "wrong.invalid" {
                    assert_eq!(status, -6);
                } else {
                    assert_eq!(status, session);
                    assert_eq!(c.input(Op::TlsSend, REQUEST, session), REQUEST.len() as i64);
                    let mut bytes = [0; 128];
                    assert_eq!(
                        c.output(Op::TlsRecv, &mut bytes, session),
                        RESPONSE.len() as i64
                    );
                    assert_eq!(&bytes[..RESPONSE.len()], RESPONSE);
                }
                c.release();
            });
            let peer = h.input(Op::TlsAccept, &[], listener);
            if name == "wrong.invalid" {
                assert!(matches!(peer, -7 | -1));
            } else {
                assert!(peer > 0, "TLS accept {peer}");
                let mut bytes = [0; 128];
                assert_eq!(
                    h.output(Op::TlsRecv, &mut bytes, peer),
                    REQUEST.len() as i64
                );
                assert_eq!(&bytes[..REQUEST.len()], REQUEST);
                assert_eq!(h.input(Op::TlsSend, RESPONSE, peer), RESPONSE.len() as i64);
                h.close(peer);
            }
            client.join().unwrap();
        });
        assert_eq!(h.0.active(), 1);
    }
    h.release();
}
