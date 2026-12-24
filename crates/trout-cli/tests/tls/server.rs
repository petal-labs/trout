use super::{FIXTURES, KEY, TIMEOUT, VALID, build_fixture};
use rustls::{
    ClientConfig, ClientConnection, RootCertStore, StreamOwned, SupportedProtocolVersion,
    crypto::aws_lc_rs,
    pki_types::{CertificateDer, ServerName, pem::PemObject},
    version::{TLS12, TLS13},
};
use std::{
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream},
    path::Path,
    process::{Child, Command, Stdio},
    sync::{Arc, mpsc},
    thread,
};
use trout_llvm::NativeScratch;
use trout_registry::encoding::pem_encode;
use trout_runtime::standard_io::{FileTable, IO_PENDING, Op};

const CA: &[u8] = include_bytes!("../fixtures/tls/ca.pem");

#[path = "mutual.rs"]
mod mutual;
#[path = "peer.rs"]
mod peer;

struct TroutServer {
    child: Child,
    lines: mpsc::Receiver<io::Result<String>>,
}

impl TroutServer {
    fn start(
        exe: &Path,
        cert: &Path,
        key: &Path,
        mode: &str,
        count: u32,
        client_ca: Option<&Path>,
    ) -> (Self, SocketAddr) {
        Self::spawn(
            Command::new(exe)
                .arg(cert)
                .arg(key)
                .arg(mode)
                .arg(count.to_string())
                .args(client_ca),
        )
    }

    fn spawn(command: &mut Command) -> (Self, SocketAddr) {
        let mut child = command.stdout(Stdio::piped()).spawn().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let server = Self { child, lines };
        let addr = server.line().parse().expect("bound listener address");
        (server, addr)
    }

    fn line(&self) -> String {
        self.lines.recv_timeout(TIMEOUT).unwrap().unwrap()
    }

    fn finish(mut self) {
        assert!(self.child.wait().unwrap().success());
    }
}

impl Drop for TroutServer {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn trout_client(exe: &Path, root: &Path, addr: SocketAddr, name: &str, policy: &str, code: i32) {
    let out = Command::new(exe)
        .arg(addr.to_string())
        .args([name, policy])
        .arg(root)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    if code == 0 {
        assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), "4588");
    }
}

// The public Trout client always offers hybrid. Restrict this peer to X25519
// to exercise classical fallback and the server's hybrid-only policy.
fn classical_client(
    addr: SocketAddr,
    version: &'static SupportedProtocolVersion,
) -> io::Result<StreamOwned<ClientConnection, TcpStream>> {
    let mut provider = aws_lc_rs::default_provider();
    provider.kx_groups = vec![aws_lc_rs::kx_group::X25519];
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_slice(CA).unwrap())
        .unwrap();
    let config = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[version])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let mut conn =
        ClientConnection::new(Arc::new(config), ServerName::try_from("localhost").unwrap())
            .unwrap();
    let mut tcp = TcpStream::connect(addr)?;
    tcp.set_read_timeout(Some(TIMEOUT))?;
    tcp.set_write_timeout(Some(TIMEOUT))?;
    while conn.is_handshaking() {
        conn.complete_io(&mut tcp)?;
    }
    Ok(StreamOwned::new(conn, tcp))
}

#[test]
fn trout_server_and_client_exchange_records_on_both_backends() {
    let dir = NativeScratch::create().unwrap();
    let leaf = Path::new(FIXTURES).join("server.der");
    let key = Path::new(FIXTURES).join("server-key.der");
    let root = dir.join("ca.der");
    fs::write(&root, CertificateDer::from_pem_slice(CA).unwrap()).unwrap();
    let chain = dir.join("chain.pem");
    let pem_key = dir.join("key.pem");
    let malformed = dir.join("bad-chain.pem");
    fs::write(
        &malformed,
        pem_encode("CERTIFICATE", VALID) + &pem_encode("CERTIFICATE", b"invalid intermediate"),
    )
    .unwrap();
    for (server_backend, client_backend) in [("cranelift", "llvm"), ("llvm", "cranelift")] {
        let server = build_fixture(&dir, "server", server_backend);
        let client = build_fixture(&dir, "client", client_backend);
        fs::write(
            &chain,
            pem_encode("CERTIFICATE", VALID) + std::str::from_utf8(CA).unwrap(),
        )
        .unwrap();
        fs::write(&pem_key, pem_encode("PRIVATE KEY", KEY)).unwrap();
        let (listener, addr) =
            TroutServer::start(&server, &chain, &pem_key, "files-prefer", 3, None);
        // Subsequent handshakes use the listener's already-loaded identity.
        fs::remove_file(&chain).unwrap();
        fs::remove_file(&pem_key).unwrap();
        assert!(classical_client(addr, &TLS12).is_err());
        assert_eq!(listener.line(), "-7");
        let mut peer = classical_client(addr, &TLS13).unwrap();
        let certs = peer.conn.peer_certificates().unwrap();
        assert_eq!(
            certs,
            &[
                CertificateDer::from(VALID),
                CertificateDer::from_pem_slice(CA).unwrap()
            ]
        );
        let payload: Vec<_> = (0..32771).map(|i| (i % 251) as u8).collect();
        peer.write_all(&payload).unwrap();
        peer.flush().unwrap();
        let mut reply = Vec::new();
        peer.read_to_end(&mut reply).unwrap();
        assert_eq!(reply, [255, 0, 1, 2]);
        assert_eq!(listener.line(), "29");
        trout_client(&client, &root, addr, "localhost", "require", 0);
        assert_eq!(listener.line(), "4588");
        listener.finish();

        let (listener, addr) = TroutServer::start(&server, &leaf, &key, "bytes-require", 3, None);
        assert!(classical_client(addr, &TLS13).is_err());
        assert_eq!(listener.line(), "-7");
        trout_client(&client, &root, addr, "wrong.example", "prefer", 20);
        assert_eq!(listener.line(), "-7");
        trout_client(&client, &root, addr, "localhost", "prefer", 0);
        assert_eq!(listener.line(), "4588");
        listener.finish();

        let (listener, addr) = TroutServer::start(&server, &leaf, &key, "bytes-default", 1, None);
        trout_client(&client, &root, addr, "localhost", "prefer", 0);
        assert_eq!(listener.line(), "4588");
        listener.finish();

        for (cert, private_key, exit) in [
            (&root, &key, 23),  // A certificate with a different public key.
            (&leaf, &leaf, 23), // A certificate in the private key file.
            (&key, &key, 23),   // A private key in the certificate file.
            (&malformed, &key, 23),
            (&leaf, &dir.join("missing-key"), 24),
        ] {
            let out = Command::new(&server)
                .arg(cert)
                .arg(private_key)
                .args(["files-require", "0"])
                .output()
                .unwrap();
            assert_eq!(out.status.code(), Some(exit), "{out:?}");
            assert!(
                out.stdout.is_empty(),
                "listener should not have bound an address"
            );
        }
    }
}

#[test]
fn accept_timeout_and_cancellation_release_only_the_new_socket() {
    let mut files = FileTable::default();
    let listener = files.input(Op::TlsPrepareListener as i64, b"127.0.0.1:0", 1, 100);
    assert!(listener > 0);
    assert_eq!(files.input(Op::TlsCert as i64, VALID, listener, 0), 0);
    assert_eq!(files.input(Op::TlsKey as i64, KEY, listener, 0), 0);
    let mut addr = [0; 64];
    let n = files.output(Op::NetLocal as i64, &mut addr, listener);
    let addr: SocketAddr = std::str::from_utf8(&addr[..usize::try_from(n).unwrap()])
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(files.input(Op::TlsAccept as i64, &[], listener, 200), -3);
    assert_eq!(files.active(), 1);
    let mut peer = TcpStream::connect(addr).unwrap();
    peer.set_read_timeout(Some(TIMEOUT)).unwrap();
    assert_eq!(files.input(Op::NetTimeout as i64, &[], 40, 0), 0);
    assert_eq!(files.input(Op::TlsAccept as i64, &[], listener, 200), -3);
    assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    assert_eq!(files.active(), 1);

    for has_peer in [false, true] {
        let mut peer = has_peer.then(|| TcpStream::connect(addr).unwrap());
        assert_eq!(files.input(Op::ScopeBegin as i64, &[], 2, 0), 0);
        assert_eq!(files.input(Op::NetTimeout as i64, &[], 5000, 0), 0);
        assert_eq!(
            files.input(Op::TlsAccept as i64, &[], listener, 200),
            IO_PENDING
        );
        assert_eq!(files.active(), 2 + usize::from(has_peer));
        assert_eq!(files.input(Op::ScopeCancel as i64, &[], 0, 0), 0);
        assert_eq!(files.input(Op::ScopeEnd as i64, &[], 0, 0), 0);
        if let Some(ref mut tcp) = peer {
            tcp.set_read_timeout(Some(TIMEOUT)).unwrap();
            assert_eq!(tcp.read(&mut [0]).unwrap(), 0);
        }
        assert_eq!(files.active(), 1);
    }
    files.release(100, 1);
    assert_eq!(files.active(), 0);
}
