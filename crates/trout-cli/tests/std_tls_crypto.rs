use rustls::{
    ServerConfig, ServerConnection, StreamOwned,
    crypto::{SupportedKxGroup, aws_lc_rs},
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, pem::PemObject},
};
use std::{
    fs,
    io::{self, Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

// This CA and private server key are local test fixtures for localhost.
const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tls");
const VALID: &[u8] = include_bytes!("fixtures/tls/server.der");
const EXPIRED: &[u8] = include_bytes!("fixtures/tls/expired.der");
const KEY: &[u8] = include_bytes!("fixtures/tls/server-key.der");
const TIMEOUT: Duration = Duration::from_secs(10);

#[path = "tls/server.rs"]
mod server_tests;

fn run_cli(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn crypto_vectors_and_boundaries_on_both_native_backends() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/crypto");
    for backend in ["cranelift", "llvm"] {
        for (name, expected) in [
            ("sha256.tr", 4),
            ("chacha20_poly1305.tr", 6),
            ("sha256_stream.tr", 5),
            ("sha384.tr", 4),
            ("sha512.tr", 5),
            ("aes256_gcm.tr", 4),
            ("argon2id.tr", 3),
            ("ed25519.tr", 4),
            ("ecdsa.tr", 5),
            ("x25519.tr", 4),
            ("ml_dsa.tr", 4),
            ("secret_bytes.tr", 4),
        ] {
            let fixture = dir.join(name);
            let out = run_cli(&["test", "--backend", backend, fixture.to_str().unwrap()]);
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && stdout.contains(&format!("{expected} passed; 0 failed")),
                "{backend} {name}: {stdout}{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}

fn build_fixture(dir: &Path, name: &str, backend: &str) -> PathBuf {
    let exe = dir.join(format!("{name}-{backend}"));
    let source = Path::new(FIXTURES).join(format!("{name}.tr"));
    let built = run_cli(&[
        "build",
        "--bin",
        "--backend",
        backend,
        "-o",
        exe.to_str().unwrap(),
        source.to_str().unwrap(),
    ]);
    assert!(built.status.success(), "{built:?}");
    exe
}

fn server(
    version: &'static rustls::SupportedProtocolVersion,
    groups: &[&'static dyn SupportedKxGroup],
    cert: &'static [u8],
) -> Arc<ServerConfig> {
    let mut provider = aws_lc_rs::default_provider();
    provider.kx_groups = groups.to_vec();
    Arc::new(
        ServerConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[version])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(cert)],
                PrivatePkcs8KeyDer::from(KEY).into(),
            )
            .unwrap(),
    )
}

fn exchange(
    listener: TcpListener,
    config: Option<Arc<ServerConfig>>,
    mode: &str,
) -> io::Result<()> {
    // Fail the test promptly if the Trout process exits before dialing.
    listener.set_nonblocking(true)?;
    let start = Instant::now();
    let socket = loop {
        match listener.accept() {
            Ok((socket, _)) => break socket,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && start.elapsed() < TIMEOUT => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => return Err(e),
        }
    };
    socket.set_nonblocking(false)?;
    socket.set_read_timeout(Some(TIMEOUT))?;
    socket.set_write_timeout(Some(TIMEOUT))?;
    let Some(config) = config else {
        // Read the ClientHello and wait for the timed-out client to drop TCP.
        let mut socket = socket;
        let mut hello = Vec::new();
        socket.read_to_end(&mut hello)?;
        assert!(!hello.is_empty());
        return Ok(());
    };
    let mut stream = StreamOwned::new(ServerConnection::new(config).unwrap(), socket);
    let mut payload = vec![0; 32771];
    stream.read_exact(&mut payload)?;
    assert!(
        payload
            .iter()
            .enumerate()
            .all(|(i, b)| *b == (i % 251) as u8)
    );
    if mode == "read-timeout" {
        // The client is waiting for a record and must release TCP on timeout.
        assert_eq!(stream.sock.read(&mut [0])?, 0);
        return Ok(());
    }
    stream.write_all(&[255, 0, 1, 2])?;
    stream.flush()?;
    if mode == "truncated" {
        return Ok(());
    }
    stream.conn.send_close_notify();
    stream.flush()?;
    assert_eq!(stream.read(&mut [0])?, 0, "expected TLS close_notify");
    Ok(())
}

fn check_peer(
    exe: &Path,
    root: &Path,
    peer: Option<Arc<ServerConfig>>,
    name: &str,
    mode: &'static str,
    code: i32,
    group: &str,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let serving = thread::spawn(move || exchange(listener, peer, mode));
    let output = Command::new(exe)
        .args([&address, name, mode])
        .arg(root)
        .env("SSL_CERT_FILE", Path::new(FIXTURES).join("ca.pem"))
        .env_remove("SSL_CERT_DIR")
        .output()
        .unwrap();
    let served = serving.join().unwrap();
    assert_eq!(
        output.status.code(),
        Some(code),
        "{mode} {name}: {output:?}, peer {served:?}"
    );
    assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), group);
    if code == 0 || matches!(mode, "timeout" | "read-timeout") {
        served.unwrap();
    }
}

#[test]
fn public_tls_client_authenticates_and_negotiates_on_both_backends() {
    let fixtures = Path::new(FIXTURES);
    let dir = std::env::temp_dir().join(format!("trout_tls_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let root = dir.join("ca.der");
    fs::write(
        &root,
        CertificateDer::from_pem_slice(include_bytes!("fixtures/tls/ca.pem")).unwrap(),
    )
    .unwrap();
    use aws_lc_rs::kx_group::{X25519, X25519MLKEM768};
    use rustls::version::{TLS12, TLS13};
    let hybrid = server(&TLS13, &[X25519MLKEM768, X25519], VALID);
    let classical = server(&TLS13, &[X25519], VALID);
    let expired = server(&TLS13, &[X25519], EXPIRED);
    let tls12 = server(&TLS12, &[X25519], VALID);
    let unrelated = fixtures.join("unrelated-ca.der");
    for backend in ["cranelift", "llvm"] {
        let exe = build_fixture(&dir, "client", backend);
        for (ca, server, name, policy, code, group) in [
            (&root, &hybrid, "localhost", "platform", 0, "4588"),
            (&root, &hybrid, "localhost", "require", 0, "4588"),
            (&root, &classical, "localhost", "prefer", 0, "29"),
            (&root, &classical, "localhost", "require", 21, ""),
            (&root, &classical, "localhost", "platform-require", 21, ""),
            (&root, &tls12, "localhost", "prefer", 21, ""),
            (&root, &hybrid, "wrong.example", "prefer", 20, ""),
            (&root, &expired, "localhost", "prefer", 20, ""),
            (&unrelated, &hybrid, "localhost", "prefer", 20, ""),
            (&root, &hybrid, "localhost", "truncated", 25, "4588"),
            (&root, &hybrid, "localhost", "read-timeout", 22, "4588"),
        ] {
            check_peer(&exe, ca, Some(server.clone()), name, policy, code, group);
        }
        check_peer(&exe, &root, None, "localhost", "timeout", 22, "");
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn cancellation_and_pool_exit_release_tls_handles() {
    use trout_runtime::standard_io::{FileTable, IO_PENDING, Op};
    let mut files = FileTable::default();
    let root = CertificateDer::from_pem_slice(include_bytes!("fixtures/tls/ca.pem")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let owner = 100;
    assert_eq!(
        files.input(Op::TlsRoot as i64, b"invalid DER", 0, owner),
        -5
    );
    assert_eq!(files.active(), 0);
    assert_eq!(files.input(Op::ScopeBegin as i64, &[], 2, 0), 0);
    let id = files.input(Op::TlsRoot as i64, &root, 1, owner);
    assert!(id > 0);
    assert_eq!(files.input(Op::TlsName as i64, b"localhost", id, 0), 0);
    let mut dest = [0xa5; 16];
    assert!(files.input(Op::TlsPeerIdentitySize as i64, &[], id, 0) < 0);
    assert!(files.output(Op::TlsPeerIdentity as i64, &mut dest, id) < 0);
    assert_eq!(dest, [0xa5; 16]);
    assert_eq!(files.input(Op::NetTimeout as i64, &[], 10000, 0), 0);
    assert_eq!(
        files.input(Op::TlsConnect as i64, addr.as_bytes(), id, 0),
        IO_PENDING
    );
    assert_eq!(files.input(Op::ScopeCancel as i64, &[], 0, 0), 0);
    assert_eq!(files.active(), 1, "only the task scope remains");
    assert_eq!(files.input(Op::ScopeEnd as i64, &[], 0, 0), 0);
    assert_eq!(files.active(), 0);
    assert!(files.input(Op::TlsPeerIdentitySize as i64, &[], id, 0) < 0);
    assert!(files.input(Op::TlsRoot as i64, &root, 0, owner) > 0);
    files.release(owner, 1);
    assert_eq!(files.active(), 0);
}

#[test]
fn secure_apis_require_capabilities_and_keep_streams_linear() {
    let dir: PathBuf = std::env::temp_dir().join(format!("trout_tls_check_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let source = dir.join("check.tr");
    for (program, expected) in [
        (
            "use std::crypto\nfn f(move s:crypto::Sha256,b:Bytes){let _=crypto::sha256_finalize(move s) let _=crypto::sha256_update(mut s,b)}",
            "E0320",
        ),
        (
            "use std::crypto\nfn f(s:crypto::Sha256)->i64{s.handle}",
            "E0320",
        ),
        ("fn f(b:Bytes){let _=core::sha256_update(b,1)}", "E0320"),
        (
            "use std::crypto\nfn f(mut b:Bytes){let _=crypto::secure_fill(mut b)}",
            "Rand",
        ),
        (
            "use std::tls\nfn f(mut p:@stack) ! Async,Net,Rand,Clock,Alloc(p){let _=tls::connect(mut p,\"127.0.0.1:1\",\"localhost\",1).await}",
            "FS",
        ),
        (
            "use std::tls\nfn f(move s:tls::TlsStream) ! Async,Net {let _=tls::close(move s,1).await let _=tls::negotiated_group(s)}",
            "E0320",
        ),
        (
            "use std::tls\nfn f(mut p:@stack, s:tls::TlsStream) ! Alloc(p){let _=tls::peer_identity(mut p,s)}",
            "Net",
        ),
        (
            "use std::tls\nfn f(mut p:@stack) ! Net,Rand,Alloc(p){let _=tls::listen_from_files(mut p,\"127.0.0.1:0\",\"cert\",\"key\",tls::RequireHybrid)}",
            "FS",
        ),
        (
            "use std::tls\nfn f(mut p:@stack) ! Async,Net,Rand,Clock,Alloc(p){let _=tls::connect_mutual_from_files(mut p,\"127.0.0.1:1\",\"localhost\",\"ca\",\"cert\",\"key\",tls::RequireHybrid,1).await}",
            "FS",
        ),
        (
            "use std::tls\nfn f(mut p:@stack) ! Net,Rand,Alloc(p){let _=tls::listen_mutual_from_files(mut p,\"127.0.0.1:0\",\"cert\",\"key\",\"ca\",tls::RequireHybrid)}",
            "FS",
        ),
        (
            "use std::tls\nfn f(move l:tls::TlsListener) ! Net {let _=tls::close_listener(move l) let _=tls::close_listener(move l)}",
            "E0320",
        ),
        (
            "use std::crypto\nfn f(move s:crypto::Sha384,b:Bytes){let _=crypto::sha384_finalize(move s) let _=crypto::sha384_update(mut s,b)}",
            "E0320",
        ),
        (
            "use std::crypto\nfn f(move s:crypto::Sha512,b:Bytes){let _=crypto::sha512_finalize(move s) let _=crypto::sha512_update(mut s,b)}",
            "E0320",
        ),
        (
            "use std::crypto\nfn f(move k:crypto::Ed25519SigningKey,mut p:@stack) ! Alloc(p){crypto::ed25519_close(move k) let _=crypto::ed25519_public_key(mut p,k)}",
            "E0320",
        ),
        (
            "use std::crypto\nfn f(move k:crypto::EcdsaP256SigningKey,mut p:@stack) ! Alloc(p){crypto::ecdsa_p256_close(move k) let _=crypto::ecdsa_p256_public_key(mut p,k)}",
            "E0320",
        ),
        (
            "use std::crypto\nfn f(move k:crypto::EcdsaP384SigningKey,mut p:@stack) ! Alloc(p){crypto::ecdsa_p384_close(move k) let _=crypto::ecdsa_p384_public_key(mut p,k)}",
            "E0320",
        ),
        (
            "use std::crypto\nfn f(move k:crypto::X25519SecretKey,mut p:@stack) ! Alloc(p){crypto::x25519_close(move k) let _=crypto::x25519_public_key(mut p,k)}",
            "E0320",
        ),
        (
            "use std::crypto\nfn f(move k:crypto::MlDsa65SigningKey,mut p:@stack) ! Alloc(p){crypto::ml_dsa65_close(move k) let _=crypto::ml_dsa65_public_key(mut p,k)}",
            "E0320",
        ),
        (
            "use std::crypto\nfn f(move k:crypto::MlDsa87SigningKey,mut p:@stack) ! Alloc(p){crypto::ml_dsa87_close(move k) let _=crypto::ml_dsa87_public_key(mut p,k)}",
            "E0320",
        ),
        (
            "use std::crypto\nfn f(move s:crypto::SecretBytes){crypto::secret_close(move s) let _=crypto::secret_len(s)}",
            "E0320",
        ),
        (
            "use std::crypto\nfn f(k:crypto::Ed25519SigningKey)->i64{k.handle}",
            "E0320",
        ),
        (
            "use std::crypto\nfn f(k:crypto::EcdsaP256SigningKey)->i64{k.handle}",
            "E0320",
        ),
        (
            "use std::crypto\nfn f(k:crypto::EcdsaP384SigningKey)->i64{k.handle}",
            "E0320",
        ),
        (
            "use std::crypto\nfn f(k:crypto::X25519SecretKey)->i64{k.handle}",
            "E0320",
        ),
        (
            "use std::crypto\nfn f(k:crypto::MlDsa65SigningKey)->i64{k.handle}",
            "E0320",
        ),
        (
            "use std::crypto\nfn f(k:crypto::MlDsa87SigningKey)->i64{k.handle}",
            "E0320",
        ),
        (
            "use std::crypto\nfn f(s:crypto::SecretBytes)->i64{s.handle}",
            "E0320",
        ),
        ("fn f(b:Bytes){let _=core::sha384_update(b,1)}", "E0320"),
        ("fn f(b:Bytes){let _=core::sha512_update(b,1)}", "E0320"),
        ("fn f(){let _=core::ed25519_close(\"\",1)}", "E0320"),
        ("fn f(){let _=core::ecdsa_p256_close(\"\",1)}", "E0320"),
        ("fn f(){let _=core::ecdsa_p384_close(\"\",1)}", "E0320"),
        ("fn f(){let _=core::x25519_close(\"\",1)}", "E0320"),
        ("fn f(){let _=core::ml_dsa65_close(\"\",1)}", "E0320"),
        ("fn f(){let _=core::ml_dsa87_close(\"\",1)}", "E0320"),
        ("fn f(){let _=core::secret_close(\"\",1)}", "E0320"),
        (
            "use std::crypto\nfn f(mut p:@stack) ! Alloc(p){let _=crypto::ed25519_generate(mut p)}",
            "Rand",
        ),
        (
            "use std::crypto\nfn f(mut p:@stack) ! Alloc(p){let _=crypto::ecdsa_p256_generate(mut p)}",
            "Rand",
        ),
        (
            "use std::crypto\nfn f(mut p:@stack) ! Alloc(p){let _=crypto::ecdsa_p384_generate(mut p)}",
            "Rand",
        ),
        (
            "use std::crypto\nfn f(mut p:@stack) ! Alloc(p){let _=crypto::x25519_generate(mut p)}",
            "Rand",
        ),
        (
            "use std::crypto\nfn f(mut p:@stack) ! Alloc(p){let _=crypto::ml_dsa65_generate(mut p)}",
            "Rand",
        ),
        (
            "use std::crypto\nfn f(mut p:@stack) ! Alloc(p){let _=crypto::ml_dsa87_generate(mut p)}",
            "Rand",
        ),
        (
            "use std::crypto\nfn f(mut p:@stack) ! Alloc(p){let _=crypto::secret_generate(mut p,32)}",
            "Rand",
        ),
    ] {
        fs::write(&source, program).unwrap();
        let out = run_cli(&["check", source.to_str().unwrap()]);
        let message = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !out.status.success() && message.contains(expected),
            "{message}"
        );
    }
    fs::remove_dir_all(dir).unwrap();
}
