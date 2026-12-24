use super::{FIXTURES, TroutServer, build_fixture};
use rustls::pki_types::{CertificateDer, pem::PemObject};
use std::{
    fs,
    net::SocketAddr,
    path::Path,
    process::{Command, Output},
};
use trout_llvm::NativeScratch;
use trout_registry::encoding::{hex_encode, pem_encode};

fn connect(exe: &Path, address: SocketAddr, client_chain: &Path) -> Output {
    let fixtures = Path::new(FIXTURES);
    Command::new(exe)
        .arg(address.to_string())
        .args(["localhost", "client"])
        .arg(fixtures.join("ca.pem"))
        .arg(client_chain)
        .arg(fixtures.join("client-key.der"))
        .output()
        .unwrap()
}

fn report(chain: &[CertificateDer<'_>], names: &[(&str, &str)]) -> Vec<String> {
    let mut lines = vec!["4588".into(), chain.len().to_string()];
    lines.extend(chain.iter().map(|cert| hex_encode(cert.as_ref())));
    lines.push(names.len().to_string());
    for (kind, name) in names {
        lines.push((*kind).into());
        lines.push((*name).into());
    }
    lines
}

#[test]
fn trout_peer_identity_exposes_the_verified_path_and_leaf_names() {
    let dir = NativeScratch::create().unwrap();
    let fixtures = Path::new(FIXTURES);
    let server_cert = fixtures.join("server.der");
    let server_key = fixtures.join("server-key.der");
    let expected_server = report(
        &[CertificateDer::from(fs::read(&server_cert).unwrap())],
        &[("dns", "localhost")],
    );
    let named_ca = fs::read(fixtures.join("named-client-ca.der")).unwrap();
    let trust = dir.join("trusted-clients.pem");
    fs::write(
        &trust,
        pem_encode("CERTIFICATE", &named_ca)
            + &pem_encode(
                "CERTIFICATE",
                &fs::read(fixtures.join("client-ca.der")).unwrap(),
            ),
    )
    .unwrap();

    let named: Vec<_> = CertificateDer::pem_file_iter(fixtures.join("named-client-chain.pem"))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let wire = dir.join("client-wire.pem");
    // Send an unrelated certificate before the real intermediate and append
    // the root. Only the leaf and selected intermediate belong in the result.
    fs::write(
        &wire,
        pem_encode("CERTIFICATE", named[0].as_ref())
            + &pem_encode("CERTIFICATE", &fs::read(&server_cert).unwrap())
            + &pem_encode("CERTIFICATE", named[1].as_ref())
            + &pem_encode("CERTIFICATE", &named_ca),
    )
    .unwrap();
    let expected_named = report(
        &named,
        &[
            ("uri", "spiffe://trout.test/workers/one"),
            ("dns", "Worker.trout.test"),
            ("email", "worker@trout.test"),
            ("ip", "192.0.2.7"),
            ("ip", "2001:db8::7"),
            ("oid", "1.2.3.4"),
            ("der", "a00c06032a0304a0050c03666f6f"),
            ("uri", "spiffe://trout.test/workers/two"),
        ],
    );
    let no_san = fixtures.join("client-chain.pem");
    let unnamed: Vec<_> = CertificateDer::pem_file_iter(&no_san)
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let expected_unnamed = report(&unnamed, &[]);

    for (server_backend, client_backend) in [("cranelift", "llvm"), ("llvm", "cranelift")] {
        let server = build_fixture(&dir, "peer", server_backend);
        let client = build_fixture(&dir, "peer", client_backend);
        let (listener, addr) = TroutServer::start(
            &server,
            &server_cert,
            &server_key,
            "server",
            3,
            Some(&trust),
        );
        for (chain, expected) in [
            (&wire, Some(&expected_named)),
            (&fixtures.join("untrusted-client-chain.pem"), None),
            (&no_san, Some(&expected_unnamed)),
        ] {
            let out = connect(&client, addr, chain);
            if let Some(lines) = expected {
                assert!(out.status.success(), "{client_backend}: {out:?}");
                assert_eq!(
                    String::from_utf8(out.stdout)
                        .unwrap()
                        .lines()
                        .collect::<Vec<_>>(),
                    expected_server
                );
                for line in lines {
                    assert_eq!(listener.line(), *line, "{server_backend}");
                }
            } else {
                assert_eq!(out.status.code(), Some(20), "{out:?}");
                assert!(out.stdout.is_empty());
                assert_eq!(listener.line(), "rejected");
            }
        }
        listener.finish();

        let (listener, addr) =
            TroutServer::start(&server, &server_cert, &server_key, "server", 1, None);
        let out = connect(&client, addr, &wire);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(listener.line(), "4588");
        assert_eq!(listener.line(), "anonymous");
        listener.finish();
    }
}
