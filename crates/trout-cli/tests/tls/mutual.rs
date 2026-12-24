use super::{CA, FIXTURES, TroutServer, build_fixture};
use rustls::pki_types::{CertificateDer, pem::PemObject};
use std::{
    fs,
    net::SocketAddr,
    path::Path,
    process::{Command, Output},
};
use trout_llvm::NativeScratch;
use trout_registry::encoding::pem_encode;

fn client(
    exe: &Path,
    addr: SocketAddr,
    name: &str,
    mode: &str,
    server_ca: &Path,
    identity: Option<(&Path, &Path)>,
) -> Output {
    let mut command = Command::new(exe);
    command
        .arg(addr.to_string())
        .args([name, mode])
        .arg(server_ca);
    if let Some((chain, key)) = identity {
        command.arg(chain).arg(key);
    }
    command.output().unwrap()
}

#[test]
fn mutual_authentication_over_hybrid_tls_on_both_backends() {
    let dir = NativeScratch::create().unwrap();
    let fixtures = Path::new(FIXTURES);
    let server_ca = dir.join("server-ca.der");
    let server_ca_pem = fixtures.join("ca.pem");
    fs::write(&server_ca, CertificateDer::from_pem_slice(CA).unwrap()).unwrap();
    let server_chain = fixtures.join("server.der");
    let server_key = fixtures.join("server-key.der");
    let client_ca = fixtures.join("client-ca.der");
    let client_chain = fixtures.join("client-chain.pem");
    let unknown = fixtures.join("untrusted-client-chain.pem");
    let wrong_usage = fixtures.join("client-wrong-usage.der");
    let client_key = fixtures.join("client-key.der");
    let client_pem_key = dir.join("client-key.pem");
    fs::write(
        &client_pem_key,
        pem_encode("PRIVATE KEY", &fs::read(&client_key).unwrap()),
    )
    .unwrap();
    let client_ca_bundle = dir.join("client-roots.pem");
    fs::write(
        &client_ca_bundle,
        pem_encode(
            "CERTIFICATE",
            &fs::read(fixtures.join("unrelated-ca.der")).unwrap(),
        ) + &pem_encode("CERTIFICATE", &fs::read(&client_ca).unwrap()),
    )
    .unwrap();
    let leaf_only = dir.join("client-leaf.der");
    fs::write(
        &leaf_only,
        CertificateDer::from_pem_slice(&fs::read(&client_chain).unwrap()).unwrap(),
    )
    .unwrap();

    for (server_backend, client_backend, server_mode, client_mode, trust, key) in [
        (
            "cranelift",
            "llvm",
            "mutual-bytes",
            "mutual-files",
            &client_ca_bundle,
            &client_pem_key,
        ),
        (
            "llvm",
            "cranelift",
            "mutual-files",
            "mutual-bytes",
            &client_ca,
            &client_key,
        ),
    ] {
        let server = build_fixture(&dir, "server", server_backend);
        let peer = build_fixture(&dir, "client", client_backend);
        let (listener, addr) = TroutServer::start(
            &server,
            &server_chain,
            &server_key,
            server_mode,
            8,
            Some(trust),
        );
        // The same listener must accept the last valid client after every rejection.
        // The untrusted chain includes its self-signed root and uses the same leaf key.
        for (name, ca, chain, code, server_result) in [
            ("localhost", &server_ca, Some(&client_chain), 0, "4588"),
            ("localhost", &server_ca, None, 20, "-6"),
            ("localhost", &server_ca, Some(&unknown), 20, "-6"),
            ("localhost", &server_ca, Some(&leaf_only), 20, "-6"),
            ("localhost", &server_ca, Some(&wrong_usage), 20, "-6"),
            // Here the client rejects the server and aborts the handshake.
            ("wrong.example", &server_ca, Some(&client_chain), 20, "-7"),
            ("localhost", &client_ca, Some(&client_chain), 20, "-7"),
            ("localhost", &server_ca_pem, Some(&client_chain), 0, "4588"),
        ] {
            let mode = if chain.is_some() {
                client_mode
            } else {
                "mutual-no-cert"
            };
            let out = client(
                &peer,
                addr,
                name,
                mode,
                ca,
                chain.map(|path| (path.as_path(), key.as_path())),
            );
            assert_eq!(
                out.status.code(),
                Some(code),
                "{server_backend}, {mode}, {chain:?}, {name}: {out:?}"
            );
            if code == 0 {
                assert_eq!(out.stdout, b"4588\n");
            }
            assert_eq!(listener.line(), server_result, "{mode}, {chain:?}, {name}");
        }
        listener.finish();

        // A bad trust store must fail before binding. An invalid client identity
        // must fail locally even when the destination is no longer listening.
        let malformed = dir.join("malformed.pem");
        fs::write(
            &malformed,
            pem_encode("CERTIFICATE", &fs::read(&client_ca).unwrap())
                + &pem_encode("CERTIFICATE", b"invalid trust anchor"),
        )
        .unwrap();
        let out = Command::new(&server)
            .arg(&server_chain)
            .arg(&server_key)
            .args([server_mode, "0"])
            .arg(&malformed)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(23), "{out:?}");
        assert!(out.stdout.is_empty());
        for (ca, key) in [(&server_ca, &server_key), (&malformed, &client_key)] {
            let out = client(
                &peer,
                addr,
                "localhost",
                client_mode,
                ca,
                Some((&client_chain, key)),
            );
            assert_eq!(out.status.code(), Some(23), "{out:?}");
            assert!(out.stdout.is_empty());
        }
    }
}

#[test]
fn spiffe_listener_authorizes_single_and_multiple_exact_leaf_uris_over_hybrid_tls() {
    const REQUIRED: &str = "spiffe://trout.test/workers/one";
    const ALLOWED: [&str; 2] = [
        "spiffe://trout.test/workers/two",
        "spiffe://trout.test/workers/One",
    ];
    let dir = NativeScratch::create().unwrap();
    let fixtures = Path::new(FIXTURES);
    let server_cert = fixtures.join("server.der");
    let server_key = fixtures.join("server-key.der");
    let server_ca = dir.join("server-ca.der");
    fs::write(&server_ca, CertificateDer::from_pem_slice(CA).unwrap()).unwrap();
    let client_ca = fixtures.join("spiffe-ca.der");
    let client_bundle = dir.join("trusted-clients.pem");
    fs::write(
        &client_bundle,
        pem_encode("CERTIFICATE", &fs::read(&client_ca).unwrap())
            + &pem_encode(
                "CERTIFICATE",
                &fs::read(fixtures.join("named-client-ca.der")).unwrap(),
            ),
    )
    .unwrap();
    let key = fixtures.join("client-key.der");
    let worker_one = fixtures.join("spiffe-match.der");
    let case_variant = fixtures.join("spiffe-different.der");
    // The URI-less leaf sends both a listed URI on an extra certificate and
    // the original single policy's required URI on its issuer.
    let no_uri = dir.join("spiffe-no-uri-chain.pem");
    fs::write(
        &no_uri,
        pem_encode(
            "CERTIFICATE",
            &fs::read(fixtures.join("spiffe-no-uri.der")).unwrap(),
        ) + &pem_encode("CERTIFICATE", &fs::read(&case_variant).unwrap())
            + &pem_encode("CERTIFICATE", &fs::read(&client_ca).unwrap()),
    )
    .unwrap();
    let worker_two = fixtures.join("named-client-chain.pem");

    for (server_backend, client_backend, mode, list_mode) in [
        ("llvm", "cranelift", "spiffe-files", "spiffe-list-files"),
        ("cranelift", "llvm", "spiffe-bytes", "spiffe-list-bytes"),
    ] {
        let server = build_fixture(&dir, "server", server_backend);
        let peer = build_fixture(&dir, "client", client_backend);
        let check = |listener: &TroutServer, addr, chain: Option<&Path>, code, result| {
            let mode = if chain.is_some() {
                "mutual-files"
            } else {
                "mutual-no-cert"
            };
            let out = client(
                &peer,
                addr,
                "localhost",
                mode,
                &server_ca,
                chain.map(|c| (c, key.as_path())),
            );
            assert_eq!(
                out.status.code(),
                Some(code),
                "{server_backend}, {chain:?}: {out:?}"
            );
            if code == 0 {
                assert_eq!(out.stdout, b"4588\n");
            }
            assert_eq!(listener.line(), result, "{server_backend}, {chain:?}");
        };

        // All four leaves can exchange records under ordinary mTLS with the
        // allowlist listener's trust bundle, including both clients it will deny.
        let (plain, addr) = TroutServer::start(
            &server,
            &server_cert,
            &server_key,
            "mutual-files",
            4,
            Some(&client_bundle),
        );
        for chain in [&worker_one, &case_variant, &no_uri, &worker_two] {
            check(&plain, addr, Some(chain), 0, "4588");
        }
        plain.finish();

        let command = |mode: &str, ca: &Path, count: usize, uris: &[&str]| {
            let mut command = Command::new(&server);
            command
                .arg(&server_cert)
                .arg(&server_key)
                .arg(mode)
                .arg(count.to_string())
                .arg(ca)
                .args(uris);
            command
        };
        let start = |count, uri: &str| command(mode, &client_ca, count, &[uri]);
        // The client waits for the server's application acknowledgement after
        // connect. A TLS 1.3 authorization alert may arrive on that first read.
        let cases = [
            (Some(worker_one.as_path()), 0, "4588"),
            (Some(case_variant.as_path()), 27, "-8"),
            (Some(no_uri.as_path()), 27, "-8"),
            (Some(worker_two.as_path()), 20, "-6"),
            (None, 20, "-6"),
            (Some(worker_one.as_path()), 0, "4588"),
        ];
        let (listener, addr) = TroutServer::spawn(&mut start(cases.len(), REQUIRED));
        for (chain, code, result) in cases {
            check(&listener, addr, chain, code, result);
        }
        listener.finish();

        // The single rule and a one-entry list both select the second URI SAN.
        for mut single in [
            start(2, ALLOWED[1]),
            command(list_mode, &client_ca, 2, &[ALLOWED[1]]),
        ] {
            let (listener, addr) = TroutServer::spawn(&mut single);
            check(&listener, addr, Some(&case_variant), 0, "4588");
            check(&listener, addr, Some(&worker_one), 27, "-8");
            listener.finish();
        }

        let invalid = start(0, "spiffe://trout.test/workers/*").output().unwrap();
        assert_eq!(invalid.status.code(), Some(23), "{invalid:?}");
        assert!(invalid.stdout.is_empty());

        // Each allowed leaf matches exactly one entry, in a non-first URI SAN.
        // The two rejected leaves share a client key and issuer with an allowed one.
        let list = |count, uris: &[&str]| command(list_mode, &client_bundle, count, uris);
        let cases = [
            (&worker_two, 0, "4588"),
            (&worker_one, 27, "-8"),
            (&case_variant, 0, "4588"),
            (&no_uri, 27, "-8"),
            (&worker_two, 0, "4588"),
        ];
        let (listener, addr) = TroutServer::spawn(&mut list(cases.len(), &ALLOWED));
        for (chain, code, result) in cases {
            check(&listener, addr, Some(chain), code, result);
        }
        listener.finish();

        // Restrict the trust roots. A listed URI still needs a trusted certificate.
        let (listener, addr) = TroutServer::spawn(&mut command(
            list_mode,
            &client_ca,
            4,
            &[ALLOWED[1], ALLOWED[1], ALLOWED[0]],
        ));
        check(&listener, addr, Some(&worker_two), 20, "-6");
        check(&listener, addr, None, 20, "-6");
        check(&listener, addr, Some(&case_variant), 0, "4588");
        check(&listener, addr, Some(&worker_one), 27, "-8");
        listener.finish();

        for uris in [
            &[][..],
            &[ALLOWED[0], "spiffe://trout.test/workers/*", ALLOWED[1]],
        ] {
            let invalid = list(0, uris).output().unwrap();
            assert_eq!(invalid.status.code(), Some(23), "{uris:?}: {invalid:?}");
            assert!(invalid.stdout.is_empty());
        }
    }
}
